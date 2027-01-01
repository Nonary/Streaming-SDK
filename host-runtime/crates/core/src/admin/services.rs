use super::{
    Console, auth, library,
    wire::{Fault, Request, Response},
};
use serde_json::{Value, json};
use std::{fs, path::PathBuf, process::Command, time::UNIX_EPOCH};
use streaming_host_sdk::library::{LibraryCoverage, LibraryEntryKind};
use streaming_host_sdk::state::{Change, Check};

impl Console {
    pub(super) fn service(&self, req: &Request) -> Result<Response, Fault> {
        let path = req.path.as_str();
        let method = req.method.as_str();
        let args: std::collections::BTreeMap<_, _> = form_urlencoded::parse(req.query.as_bytes())
            .into_owned()
            .collect();
        let records = &self.pairing.host.records;
        let body = match (method, path) {
            ("GET", "/api/apps") => {
                let mut list = self.library.list()?;
                list["client"] = self.pairing.protocol.console();
                if let Some(features) = self.pairing.protocol.features()
                    && (features.launch || features.links.is_some())
                {
                    list["host_uuid"] = json!(self.pairing.host.id);
                    list["host_name"] = json!(self.pairing.config.snapshot()?.value.sunshine_name);
                    #[cfg(moonlight_host)]
                    if features.launch
                        && let Some(service) = self.pairing.desktop_service()
                    {
                        list["current_app"] = json!(service.current_uuid().unwrap_or_default());
                    }
                }
                list
            }
            #[cfg(moonlight_host)]
            ("POST", "/api/apps/launch") => {
                use crate::moonlight::console::StartError;
                let body = req.json()?;
                let uuid = body["uuid"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or(Fault::Invalid)?;
                let sessions = self.pairing.desktop_service().ok_or(Fault::Unavailable)?;
                sessions
                    .launch_from_console(&self.pairing, uuid, &args)
                    .map_err(|e| match e {
                        StartError::Busy => Fault::Conflict,
                        StartError::Invalid => Fault::Invalid,
                        StartError::Missing => Fault::NotFound,
                        StartError::Unavailable => Fault::Unavailable,
                    })?;
                json!({"status":true})
            }
            ("POST", p) if p.starts_with("/api/apps/system/") && p.ends_with("/restore") => {
                let key = p
                    .strip_prefix("/api/apps/system/")
                    .and_then(|s| s.strip_suffix("/restore"))
                    .ok_or(Fault::Invalid)?;
                self.library.restore(key)?
            }
            ("POST", "/api/apps/delete") => {
                let body = req.json()?;
                let uuid = body["uuid"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or(Fault::Invalid)?;
                match self.library.delete(uuid) {
                    Err(Fault::NotFound) => json!({"status":true,"removed":0}),
                    result => result?,
                }
            }
            ("POST", "/api/apps") => {
                let mode = match args.get("mode").map(String::as_str) {
                    None => library::SaveMode::Upsert,
                    Some("create") => library::SaveMode::Create,
                    Some("update") => library::SaveMode::Update,
                    _ => return Err(Fault::Invalid),
                };
                let body = req.json()?;
                let (app, expected) = if matches!(mode, library::SaveMode::Update) {
                    (
                        body.get("app").cloned().ok_or(Fault::Invalid)?,
                        Some(body.get("expected").cloned().ok_or(Fault::Invalid)?),
                    )
                } else {
                    (body, None)
                };
                if !self.pairing.protocol.validate_application(&app) {
                    return Err(Fault::Invalid);
                }
                self.library.save(app, mode, expected)?
            }
            ("POST", "/api/apps/close") => {
                if !self
                    .pairing
                    .close_application(args.get("uuid").map(String::as_str))
                {
                    return Err(Fault::Conflict);
                }
                json!({"status":true})
            }
            ("POST", "/api/apps/reorder") => self.library.reorder(&req.json()?)?,
            ("POST", "/api/apps/purge_autosync") => self.library.purge()?,
            ("POST", "/api/covers/upload") => self.library.upload(&req.json()?)?,
            ("GET", p) if p.starts_with("/api/apps/") && p.ends_with("/cover") => {
                let id = p
                    .trim_start_matches("/api/apps/")
                    .trim_end_matches("/cover");
                return match crate::artwork::for_uuid(&self.pairing, id)? {
                    crate::artwork::CoverLookup::Known(Some(cover)) => {
                        Ok(Response::bytes(cover.mime, cover.bytes))
                    }
                    crate::artwork::CoverLookup::Known(None) => self.asset("/images/box.png"),
                    crate::artwork::CoverLookup::Unknown => Err(Fault::NotFound),
                };
            }
            ("DELETE", p) if p.starts_with("/api/apps/") => self.library.delete(&p[10..])?,
            ("POST", "/api/clients/update") => {
                let mut b = req.json()?;
                let id = b["uuid"].as_str().ok_or(Fault::Invalid)?.to_owned();
                if id.len() != 64 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
                    return Err(Fault::Invalid);
                }
                let cert_key = format!("devices/{id}");
                let cert = records.get(&cert_key)?.ok_or(Fault::NotFound)?;
                b.as_object_mut().unwrap().remove("uuid");
                b.as_object_mut().unwrap().remove("connected");
                let key = format!("client-settings/{id}");
                let before = records.get(&key)?;
                let old = before
                    .as_deref()
                    .map(serde_json::from_slice::<Value>)
                    .transpose()
                    .map_err(|_| Fault::Unavailable)?
                    .unwrap_or(json!({}));
                // Protect dormant extension settings against edits even while
                // their owner is absent. Other editors may omit them.
                if b.as_object().unwrap().iter().any(|(field, value)| {
                    field.starts_with("plugins.")
                        && old.get(field) != Some(value)
                        && !self.pairing.protocol.device_keys().any(|k| k == field)
                }) {
                    return Err(Fault::Forbidden);
                }
                for field in ["allow_client_commands", "do", "undo"]
                    .into_iter()
                    .chain(self.pairing.protocol.device_keys())
                {
                    if let Some(value) = b.get(field)
                        && (value.is_null()
                            || req.header("authorization").starts_with("Bearer ")
                                && old.get(field) != Some(value))
                    {
                        return Err(Fault::Forbidden);
                    }
                }
                // Independent device editors can each send a subset of
                // the device profile. Never reset the other editor's fields.
                for (field, value) in old.as_object().ok_or(Fault::Unavailable)? {
                    if !matches!(field.as_str(), "connected" | "uuid") && b.get(field).is_none() {
                        b[field] = value.clone();
                    }
                }
                if b.get("name").is_some_and(|v| {
                    v.as_str()
                        .is_none_or(|name| name.len() > 128 || name.chars().any(char::is_control))
                }) || ["enabled", "allow_sleep"]
                    .iter()
                    .any(|&k| b.get(k).is_some_and(|v| !v.is_boolean()))
                {
                    return Err(Fault::Invalid);
                }
                let policy: crate::client::policy::ClientPolicy =
                    serde_json::from_value(b.clone()).map_err(|_| Fault::Invalid)?;
                if !policy.valid() || !self.pairing.protocol.validate_device(&mut b) {
                    return Err(Fault::Invalid);
                }
                self.pairing.update_client(
                    &cert,
                    b["enabled"] != false,
                    self.pairing.protocol.grants(&b),
                    || {
                        records.apply(
                            &[
                                Check {
                                    key: cert_key,
                                    expected: Some(cert.clone()),
                                },
                                Check {
                                    key: key.clone(),
                                    expected: before,
                                },
                            ],
                            &[Change::Put {
                                key,
                                value: b.to_string().into_bytes(),
                            }],
                        )
                    },
                )?;
                json!({"status":true,"enabled_updated":true,"allow_sleep_updated":true})
            }
            ("POST", "/api/clients/unpair-all") => {
                for key in records.list("devices/")? {
                    if let Some(cert) = records.get(&key)? {
                        self.pairing.forget(&cert)?
                    }
                }
                json!({"status":true})
            }
            ("GET" | "PUT", "/api/clients/display-layout") => self.display_layout(req)?,
            ("GET", "/api/host/stats") => self.telemetry.snapshot(),
            ("GET", "/api/host/info") => self.telemetry.info(),
            #[cfg(target_os = "linux")]
            ("POST", "/api/capture/check") => {
                let revision = req.json()?["revision"].as_u64().ok_or(Fault::Invalid)?;
                let hooks = std::env::var_os("VIBESHINE_CAPTURE_HOOKS").map(PathBuf::from);
                match self
                    .pairing
                    .virtual_screen()
                    .check_saved(hooks.as_deref(), Some(revision))
                {
                    Ok(frame) => json!({"frame": frame}),
                    Err(error) => {
                        let (status, message) = crate::capture::check_message(&error);
                        return Ok(Response::failed(status, message));
                    }
                }
            }
            ("GET", "/api/drivers") => {
                let claims = self.plugins.driver_claims()?;
                json!({"drivers": crate::drivers::inventory_with_claims(claims)})
            }
            ("GET", "/api/session/status") => {
                let status = self.pairing.session_status();
                json!({"status":true, "activeSessions":status.active_sessions,
                    "appRunning":status.application.is_some(), "paused":status.paused(),
                    "appName":status.application.unwrap_or_default()})
            }
            ("GET", "/api/rtsp/sessions" | "/api/webrtc/sessions") => json!({"sessions":[]}),
            ("GET", "/api/history/sessions") => {
                let mut ids = records.list("session-history/")?;
                ids.reverse();
                let offset = args.get("offset").and_then(|v| v.parse().ok()).unwrap_or(0);
                let limit = args
                    .get("limit")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(50)
                    .min(500);
                let mut sessions = vec![];
                for key in ids.iter().skip(offset).take(limit) {
                    if let Some(v) = records.get(key)? {
                        sessions.push(
                            serde_json::from_slice::<Value>(&v).map_err(|_| Fault::Unavailable)?,
                        )
                    }
                }
                json!({"sessions":sessions,"total":ids.len()})
            }
            ("GET" | "DELETE", p) if p.starts_with("/api/history/sessions/") => {
                let id = p.trim_start_matches("/api/history/sessions/");
                if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    return Err(Fault::Invalid);
                }
                let key = format!("session-history/{id}");
                let value = records.get(&key)?.ok_or(Fault::NotFound)?;
                if method == "DELETE" {
                    records.delete(&key)?;
                    json!({"status":true})
                } else {
                    serde_json::from_slice(&value).map_err(|_| Fault::Unavailable)?
                }
            }
            ("GET", "/api/diagnostics") => {
                let data = crate::logging::diagnostics_json()
                    .map_err(|_| Fault::Unavailable)?
                    .ok_or(Fault::Unavailable)?;
                return Ok(Response::bytes("application/json; charset=utf-8", data));
            }
            ("GET", "/api/logs") if args.get("format").map(String::as_str) == Some("json") => {
                return self.logs(&args, false);
            }
            ("GET", "/api/logs/export")
                if args.get("format").map(String::as_str) == Some("json") =>
            {
                return self.logs(&args, true);
            }
            ("GET", "/api/logs" | "/api/logs/export") => {
                let source = args.get("source").map(String::as_str).unwrap_or("sunshine");
                let mut lines = vec![];
                if source == "sunshine" {
                    if let Some(recorder) = &self.runtime.audit {
                        for e in recorder.snapshot().map_err(|_| Fault::Unavailable)? {
                            lines.push(format!(
                                "[{}] Info: audit {} {} {:?}",
                                e.timestamp
                                    .duration_since(UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_secs(),
                                e.id.get(),
                                e.condition.reason.as_str(),
                                e.decision
                            ));
                        }
                    }
                } else {
                    return Err(Fault::Provider(
                        "This host has no log producer for the selected component.",
                    ));
                }
                let tail = args
                    .get("tail")
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(lines.len());
                let text = lines[lines.len().saturating_sub(tail)..].join("\n");
                return Ok(Response::bytes(
                    "text/plain; charset=utf-8",
                    text.into_bytes(),
                ));
            }
            (
                "GET",
                "/api/steam/status" | "/api/steam/games" | "/api/lutris/status"
                | "/api/lutris/games",
            )
            | ("POST", "/api/steam/force_sync" | "/api/lutris/force_sync") => {
                self.game_integration(path)?
            }
            ("GET", "/api/frame-limiter/status") => {
                let config = self.pairing.config.snapshot()?.value;
                #[cfg(moonlight_host)]
                let active = self
                    .pairing
                    .frame_limiter_backend()
                    .map_or("none", |backend| backend.name());
                #[cfg(not(moonlight_host))]
                let active = "none";
                #[cfg(target_os = "linux")]
                let available = crate::frame_limiter::mangohud_available();
                #[cfg(not(target_os = "linux"))]
                let available = false;
                json!({
                    "enabled": config.option("frame_limiter_enable"),
                    "configured_provider": config.option("frame_limiter_provider"),
                    "active_provider": active,
                    "fps_limit": config.option("frame_limiter_fps_limit"),
                    "limiter_method": config.option("mangohud_limiter_method"),
                    "overlay_preset": config.option("mangohud_preset"),
                    "always_show_graph": config.option("mangohud_always_show_graph"),
                    "mangohud_available": available,
                })
            }
            ("GET", "/api/display-devices") => display_devices(),
            ("GET", "/api/browse") => browse(
                args.get("path").map(String::as_str),
                args.get("type").map(String::as_str),
            )?,
            ("GET", "/api/service/startup") => startup(None)?,
            ("POST", "/api/service/startup") => startup(Some(
                req.json()?["automatic"].as_bool().ok_or(Fault::Invalid)?,
            ))?,
            ("POST", "/api/restart") => {
                let mut response = Response::json(json!({"status":true}));
                if args.get("wait").is_some_and(|value| value == "1") {
                    response.next_console = Some(
                        self.runtime
                            .next_console
                            .as_ref()
                            .ok_or(Fault::Unavailable)?
                            .lock()
                            .map_err(|_| Fault::Unavailable)?
                            .take()
                            .ok_or(Fault::Conflict)?,
                    );
                }
                self.runtime
                    .restart
                    .as_ref()
                    .ok_or(Fault::Provider(
                        "Restart is managed by the embedding application.",
                    ))?
                    .try_send(())
                    .map_err(|_| Fault::Conflict)?;
                return Ok(response);
            }
            ("GET", "/api/webrtc/capabilities") => {
                json!({"enabled":false,"availability":{"state":"disabled","reason":"No WebRTC media provider is running in this core host."}})
            }
            ("GET", "/api/display/golden_status") => {
                json!({"maintenance_available":false,"exists":false,"restore_task_state":"unavailable"})
            }
            ("GET", "/api/clients/hdr-profiles") => json!({"status":true,"profiles":[]}),
            ("GET", "/api/health/crashdump") => json!({"available":false}),
            ("GET", "/api/health/vigem" | "/api/vigembus/status") => {
                json!({"installed":false,"required":false})
            }
            (
                "GET",
                "/api/health/vulkan-hdr-layer"
                | "/api/rtss/status"
                | "/api/lossless_scaling/status"
                | "/api/playnite/status",
            ) => json!({"available":false,"installed":false,"enabled":false,"active":false}),
            ("GET", "/api/playnite/categories" | "/api/playnite/games") => json!([]),
            ("GET", "/api/rtx-hdr/runtime") => {
                json!({"state":"unsupported","enabled":false,"error":"No RTX HDR provider is running."})
            }
            ("GET", "/api/logs/export_crash/manifest" | "/api/logs/export_crash") => {
                return Err(Fault::NotFound);
            }
            ("GET" | "POST" | "DELETE", p)
                if [
                    "/api/webrtc/sessions",
                    "/api/playnite/",
                    "/api/display/",
                    "/api/reset-display-device-persistence",
                    "/api/vigembus/install",
                    "/api/health/vulkan-hdr-layer/register",
                    "/api/rtx-hdr/runtime",
                    "/api/framegen/edid-refresh",
                    "/api/apps/rtx_hdr/live",
                    "/api/health/crashdump/dismiss",
                ]
                .iter()
                .any(|prefix| p.starts_with(prefix)) =>
            {
                return Err(Fault::Provider(
                    "This operation requires a provider that is unavailable on this core host.",
                ));
            }
            _ => return Err(Fault::NotFound),
        };
        Ok(Response::json(body))
    }

    pub(super) fn game_integration(&self, path: &str) -> Result<Value, Fault> {
        self.game_integration_mode(path, false)
    }

    pub(super) fn game_integration_mode(
        &self,
        path: &str,
        automatic: bool,
    ) -> Result<Value, Fault> {
        let provider = if path.starts_with("/api/steam/") {
            "steam"
        } else {
            "lutris"
        };
        // Serialize the entire Steam sync, including the settings snapshot and
        // discovery. Status and game listing requests never take this lock.
        let force_sync = path.ends_with("/force_sync");
        let _sync_guard = steam_sync_guard(&self.steam_sync, provider == "steam" && force_sync)?;
        let (settings, settings_check) = self.pairing.config.snapshot_with_check()?;
        let config = settings.value;
        let option = |k: &str| config.option(&format!("{provider}_{k}"));
        if force_sync {
            if automatic && option("auto_sync") != Some(&Value::Bool(true)) {
                return Err(Fault::Conflict);
            }
            if option("enabled") != Some(&Value::Bool(true)) {
                return Err(Fault::Provider(
                    "This game library integration is disabled in settings.",
                ));
            }
        }
        let (root, mut games, complete, absent) = if provider == "steam" {
            let snapshot = crate::library_provider::discover(
                self.pairing.library_source.as_ref(),
                &streaming_host_module_state::diagnostic_logger("steam-library"),
            )
            .map_err(|_| {
                Fault::Provider(
                    "Steam discovery failed. Existing library entries were left unchanged.",
                )
            })?;
            let complete = snapshot.coverage == LibraryCoverage::Complete;
            let absent = snapshot.coverage == LibraryCoverage::Absent;
            let games = snapshot
                .entries
                .into_iter()
                .map(|entry| {
                    let tool = entry.kind == LibraryEntryKind::Tool;
                    json!({"appid":entry.id,"steam_id":entry.id,"id":entry.id,"name":entry.name,
                    "installed":true,"tool":tool,"install_dir":entry.install_dir,
                    "last_played":entry.last_played.unwrap_or(0)})
                })
                .collect();
            (snapshot.source_location, games, complete, absent)
        } else {
            let (root, games) = library::lutris_games()?;
            (root, games, true, false)
        };
        let excluded = option("exclude_games").and_then(Value::as_array);
        for game in &mut games {
            let exclude = excluded.is_some_and(|items| {
                items.iter().any(|v| {
                    if provider == "steam" {
                        steam_excluded_game(v, game)
                    } else {
                        v == &game["id"] || v.get("id") == Some(&game["id"])
                    }
                })
            });
            game["excluded"] = exclude.into();
            game["filtered"] = (exclude
                || (provider == "steam"
                    && game["tool"] == true
                    && option("include_tools") != Some(&Value::Bool(true)))
                || (provider == "lutris"
                    && game["steam_backed"] == true
                    && option("include_steam") != Some(&Value::Bool(true))))
            .into();
        }
        if path.ends_with("/games") {
            return Ok(json!({"games":games}));
        }
        // Status and reconciliation use the same effective recent selection.
        // Keep /games above unfiltered so the picker can display all titles.
        if provider == "steam" && option("sync_all_installed") != Some(&Value::Bool(true)) {
            let days = option("recent_max_age_days")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let now = auth::now();
            let cutoff = if days > 0 {
                Some(now.saturating_sub(days.saturating_mul(86400)))
            } else {
                None
            };
            let limit = option("recent_games").and_then(Value::as_u64).unwrap_or(10) as usize;
            filter_recent_steam(&mut games, cutoff, now, limit);
        }
        if force_sync {
            if absent || (provider == "lutris" && root.is_none()) {
                return Err(Fault::Provider("The local game library was not found."));
            }
            let mut result = self.library.sync(
                provider,
                &games,
                option("autosync_remove_uninstalled") == Some(&Value::Bool(true))
                    || (provider == "steam"
                        && option("sync_all_installed") != Some(&Value::Bool(true))),
                complete,
                excluded.map(Vec::as_slice).unwrap_or(&[]),
                if provider == "steam" {
                    std::slice::from_ref(&settings_check)
                } else {
                    &[]
                },
            )?;
            result["complete"] = complete.into();
            return Ok(result);
        }
        let mut status = json!({"available":if provider == "steam" { !absent } else { root.is_some() },"complete":complete,"enabled":option("enabled").and_then(Value::as_bool).unwrap_or(false),"game_count":games.len(),"importable_game_count":games.iter().filter(|g|g["filtered"]!=true).count(),"database_path":root});
        for key in [
            "auto_sync",
            "sync_all_installed",
            "recent_games",
            "recent_max_age_days",
            "autosync_remove_uninstalled",
            "include_tools",
            "include_steam",
            "exclude_games",
        ] {
            if let Some(v) = option(key) {
                status[key] = v.clone()
            }
        }
        Ok(status)
    }
}
fn steam_excluded_game(exclusion: &Value, game: &Value) -> bool {
    if exclusion == &game["id"] {
        return true;
    }
    exclusion
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty() && game["id"].as_str() == Some(id))
        || exclusion
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| {
                !name.is_empty()
                    && game["name"]
                        .as_str()
                        .is_some_and(|actual| actual.eq_ignore_ascii_case(name))
            })
}
fn steam_sync_guard(
    lock: &std::sync::Mutex<()>,
    is_steam_sync: bool,
) -> Result<Option<std::sync::MutexGuard<'_, ()>>, Fault> {
    if is_steam_sync {
        Ok(Some(lock.lock().map_err(|_| Fault::Unavailable)?))
    } else {
        Ok(None)
    }
}

fn filter_recent_steam(games: &mut [Value], cutoff: Option<u64>, now: u64, limit: usize) {
    games.sort_by_key(|g| std::cmp::Reverse(g["last_played"].as_u64().unwrap_or(0)));
    let mut selected = 0;
    for game in games {
        let last_played = game["last_played"].as_u64().unwrap_or(0);
        if game["filtered"] == true
            || last_played == 0
            || cutoff.is_some_and(|start| last_played < start || last_played > now)
            || selected >= limit
        {
            game["filtered"] = true.into();
        } else {
            selected += 1;
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn display_devices() -> Value {
    let outputs = match streaming_host_display_engine::windows::active_outputs() {
        Ok(outputs) => outputs,
        Err(error) => {
            let logger = streaming_host_module_state::diagnostic_logger(crate::log_owner::DISPLAY);
            let _ = logger.log_warning(
                "Windows display inventory is unavailable",
                &error.to_string(),
                "The console cannot list verified physical outputs for selection",
            );
            return json!([]);
        }
    };
    Value::Array(
        outputs.into_iter().map(|output| json!({
            "device_id": output.device_name,
            "display_name": output.device_name,
            "friendly_name": output.device_name,
            "info": {
                "active": true,
                "resolution": {"width": output.mode.width, "height": output.mode.height},
                "refresh_rate": {"numerator": output.mode.refresh_millihz, "denominator": 1000},
            },
        })).collect(),
    )
}

#[cfg(target_os = "macos")]
fn display_devices() -> Value {
    let outputs = match streaming_host_display_engine::macos::active_outputs() {
        Ok(outputs) => outputs,
        Err(error) => {
            let logger = streaming_host_module_state::diagnostic_logger(crate::log_owner::DISPLAY);
            let _ = logger.log_warning(
                "macOS display inventory is unavailable",
                &error.to_string(),
                "The console cannot list verified physical outputs for selection",
            );
            return json!([]);
        }
    };
    Value::Array(
        outputs
            .into_iter()
            .map(|output| {
                let id = output.display_id.to_string();
                json!({
                    "device_id": id,
                    "display_name": id,
                    "friendly_name": format!("Display {id}"),
                    "info": {
                        "active": true,
                        "resolution": {"width": output.width, "height": output.height},
                    },
                })
            })
            .collect(),
    )
}

#[cfg(not(any(target_os = "macos", all(windows, target_arch = "x86_64"))))]
fn display_devices() -> Value {
    let mut displays = vec![];
    if let Ok(entries) = fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            if fs::read_to_string(entry.path().join("status"))
                .is_ok_and(|s| s.trim() == "connected")
            {
                let name = entry.file_name().to_string_lossy().into_owned();
                displays.push(json!({"device_id":name,"display_name":name,"friendly_name":name,"info":{"active":fs::read_to_string(entry.path().join("enabled")).is_ok_and(|s|s.trim()=="enabled")}}))
            }
        }
    }
    Value::Array(displays)
}
fn browse(path: Option<&str>, kind: Option<&str>) -> Result<Value, Fault> {
    let path = path
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
        });
    if !path.is_absolute() {
        return Err(Fault::Invalid);
    }
    let path = path.canonicalize().map_err(|_| Fault::NotFound)?;
    let mut entries = vec![];
    for entry in fs::read_dir(&path)
        .map_err(|_| Fault::NotFound)?
        .flatten()
        .take(4096)
    {
        let Some(t) = entry.file_type().ok() else {
            continue;
        };
        if t.is_dir() || (kind != Some("directory") && t.is_file()) {
            entries.push(json!({"path":entry.path(),"name":entry.file_name().to_string_lossy(),"type":if t.is_dir(){"directory"}else{"file"}}))
        }
    }
    entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(
        json!({"path":path,"parent":path.parent().map(|p|p.to_string_lossy()).unwrap_or_default(),"entries":entries}),
    )
}
fn startup(set: Option<bool>) -> Result<Value, Fault> {
    let Some(unit) = crate::product()
        .user_service
        .filter(|unit| std::env::var("VIBESHINE_USER_SERVICE").as_deref() == Ok(*unit))
    else {
        if set.is_some() {
            return Err(Fault::Provider("This instance is managed by its launcher."));
        }
        return Ok(json!({"status":true,"installed":false,"can_change":false}));
    };
    if let Some(enable) = set {
        let op = if enable { "enable" } else { "disable" };
        if !Command::new("systemctl")
            .args(["--user", op, unit])
            .status()
            .map_err(|_| Fault::Unavailable)?
            .success()
        {
            return Err(Fault::Unavailable);
        }
    }
    let out = Command::new("systemctl")
        .args(["--user", "is-enabled", unit])
        .output()
        .map_err(|_| Fault::Unavailable)?;
    Ok(
        json!({"status":true,"installed":true,"can_change":true,"automatic":out.status.success(),"start_type":if out.status.success() {"automatic"} else {"manual"}}),
    )
}

#[cfg(test)]
mod steam_policy_tests {
    use super::*;

    #[test]
    fn steam_syncs_serialize_while_status_does_not_wait() {
        use std::{
            sync::{Arc, Barrier, Mutex, mpsc},
            time::Duration,
        };
        let lock = Arc::new(Mutex::new(()));
        let entered = Arc::new(Barrier::new(2));
        let resume = Arc::new(Barrier::new(2));
        let first = {
            let (lock, entered, resume) = (lock.clone(), entered.clone(), resume.clone());
            std::thread::spawn(move || {
                let _guard = steam_sync_guard(&lock, true).unwrap();
                entered.wait();
                resume.wait();
            })
        };
        entered.wait();
        let (tx, rx) = mpsc::channel();
        let second = {
            let lock = lock.clone();
            std::thread::spawn(move || {
                let _guard = steam_sync_guard(&lock, true).unwrap();
                tx.send(()).unwrap();
            })
        };
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
        assert!(steam_sync_guard(&lock, false).unwrap().is_none());
        resume.wait();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        first.join().unwrap();
        second.join().unwrap();
    }

    #[test]
    fn recent_selection_keeps_exclusions_and_never_played_outside_the_limit() {
        let mut games = vec![
            json!({"id":"1","last_played":200,"filtered":true,"excluded":true}),
            json!({"id":"2","last_played":100,"filtered":false}),
            json!({"id":"3","last_played":50,"filtered":false}),
            json!({"id":"4","last_played":0,"filtered":false}),
        ];
        filter_recent_steam(&mut games, None, 100, 1);
        assert_eq!(
            games
                .iter()
                .filter(|g| g["filtered"] != true)
                .map(|g| g["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["2"]
        );
        assert_eq!(games[0]["excluded"], true);
        filter_recent_steam(&mut games, Some(101), 200, 1);
        assert!(games.iter().all(|g| g["filtered"] == true));
    }

    #[test]
    fn name_only_exclusions_and_bounded_future_timestamps() {
        let game = json!({"id":"42","name":"Game"});
        assert!(steam_excluded_game(&json!({"name":"gAmE"}), &game));
        assert!(steam_excluded_game(
            &json!({"id":"99","name":"game"}),
            &game
        ));
        assert!(steam_excluded_game(
            &json!({"id":"42","name":"Other"}),
            &game
        ));
        assert!(steam_excluded_game(&json!("42"), &game));
        assert!(!steam_excluded_game(
            &json!({"id":"99","name":"Other"}),
            &game
        ));
        let mut games = vec![
            json!({"id":"1","last_played":101}),
            json!({"id":"2","last_played":99}),
        ];
        filter_recent_steam(&mut games, Some(1), 100, 1);
        assert_eq!(games[0]["filtered"], true);
        assert_ne!(games[1]["filtered"], true);
    }
}
