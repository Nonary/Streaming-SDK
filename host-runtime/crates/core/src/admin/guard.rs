//! One policy boundary for the authenticated console and integration tokens.
//! New writes need owner proof unless this list explicitly classifies them.
use super::*;
use auth::{Action, Audience, Role};

// Never serialize this dispatch capability onto a worker channel. The
// manager bridge consumes it once, on the same stack as the verified request.
pub(super) struct Grant(Action);

pub(super) struct Authentication {
    pub session: bool,
    pub bearer: bool,
    pub configured: bool,
}
pub(super) enum Gate {
    Challenge(Response),
    Allowed(Grant),
}
impl Grant {
    pub(super) fn require(self, expected: Action) -> Result<(), Fault> {
        if self.0 == expected {
            Ok(())
        } else {
            Err(Fault::Forbidden)
        }
    }
    #[cfg(test)]
    pub(super) fn fixture(action: Action) -> Self {
        Self(action)
    }
}
fn actor(peer: std::net::IpAddr, session: &str, token: Option<&str>) -> String {
    match token {
        Some(raw) if !raw.is_empty() => format!("token/{raw}"),
        _ if !session.is_empty() => format!("session/{session}"),
        _ => format!("peer/{peer}"),
    }
}

fn preference(key: &str) -> bool {
    matches!(
        key,
        "sunshine_name"
            | "locale"
            | "min_log_level"
            | "audio_format"
            | "audio_sink"
            | "audio_sink_capture_only"
            | "av1_mode"
            | "capture"
            | "encoder"
            | "fec_percentage"
            | "force_video_header_replace"
            | "frame_limiter_enable"
            | "frame_limiter_fps_limit"
            | "frame_limiter_disable_vsync"
            | "frame_limiter_provider"
            | "hardware_metrics"
            | "hardware_metrics_interval"
            | "hevc_mode"
            | "high_quality_audio"
            | "high_resolution_scrolling"
            | "max_bitrate"
            | "min_threads"
            | "minimum_fps_target"
            | "qp"
            | "rtx_hdr"
            | "stream_audio"
            | "system_tray"
            | "video_max_batch_size_kb"
            | "virtual_sink"
            | "vulkan_hdr_layer"
            | "wayland_hdr_compatibility"
            | "wgc_direct_encoder_input"
            | "wgc_pacing_smoothing"
    ) || [
        "amd_",
        "nvenc_",
        "qsv_",
        "rtx_hdr_",
        "sw_",
        "vaapi_",
        "vk_",
        "vt_",
        "realtime_stats_",
        "dd_",
        "virtual_display_",
    ]
    .iter()
    .any(|prefix| key.starts_with(prefix))
}

impl Console {
    fn action(&self, req: &Request, configured: bool) -> Result<Action, Fault> {
        use Action::*;
        let action = match (req.method.as_str(), req.path.as_str()) {
            ("GET", _) => Read,
            ("POST", "/api/auth/logout") => Preference,
            ("POST", "/api/core-updates" | "/api/plugins/updates")
                if req.json()?.get("action").and_then(Value::as_str) == Some("check") =>
            {
                Preference
            }
            ("POST", "/api/auth/login") => Login,
            ("POST", "/api/security/enroll") => Enroll,
            ("POST", "/api/password") if !configured => Identity,
            (
                _,
                "/api/password"
                | "/api/security/recover"
                | "/api/security/reset"
                | "/api/security/codes",
            ) => Identity,
            (_, "/api/pairing/qr") => Preference, // Additional ticket-bound authorization below.
            (_, "/api/pin" | "/api/otp" | "/api/security/phone") => Devices,
            (_, p) if p.starts_with("/api/clients/") => Devices,
            (_, "/api/apps/reorder" | "/api/covers/upload" | "/api/capture/check") => Preference,
            (_, p) if p.starts_with("/api/apps") => Applications,
            ("PATCH", "/api/config")
                if req
                    .json()?
                    .as_object()
                    .is_some_and(|v| v.keys().all(|k| preference(k))) =>
            {
                Preference
            }
            (_, "/api/config") => Exposure,
            (_, "/api/core-updates" | "/api/plugins/updates") => Updates,
            (_, "/api/plugins/permissions" | "/api/security/revoke-all") => Authority,
            ("PUT", p) if p.starts_with("/api/plugins/settings/") => {
                let id = &p["/api/plugins/settings/".len()..];
                if let Some(keys) = self.pairing.console_preferences.get(id)
                    && req.json()?["values"]
                        .as_object()
                        .is_some_and(|v| v.keys().all(|k| keys.contains(&k.as_str())))
                {
                    Preference
                } else {
                    Provider
                }
            }
            (_, p) if p.starts_with("/api/token") || p.starts_with("/api/auth/") => Authority,
            _ => System,
        };
        Ok(action)
    }

    pub(super) fn guarded(
        &self,
        req: &Request,
        audience: &Audience,
        peer: std::net::IpAddr,
        authentication: Authentication,
        id: &str,
    ) -> Result<Gate, Fault> {
        let Authentication {
            session,
            bearer,
            configured,
        } = authentication;
        let role = audience.role;
        let local = role == Role::Local;
        let action = self.action(req, configured)?;
        let login = action == Action::Login;
        let setup = !configured && req.path == "/api/password";
        if action == Action::Read || action == Action::Preference {
            return Ok(Gate::Allowed(Grant(action)));
        }
        if setup {
            let status = self.pairing.session_status();
            if !local || status.active_sessions != 0 || status.paused() {
                return Err(Fault::Forbidden);
            }
            return Ok(Gate::Allowed(Grant(action)));
        }
        let recovery =
            local && configured && req.method == "POST" && req.path == "/api/security/recover";
        if bearer || (!login && !session && !recovery) {
            return Err(if bearer {
                Fault::Forbidden
            } else {
                Fault::Unauthorized
            });
        }
        let status = self.pairing.session_status();
        let idle = status.active_sessions == 0 && !status.paused();
        if recovery && !idle {
            return Err(Fault::Conflict);
        }
        if req.path == "/api/apps/launch" && !idle {
            return Err(Fault::Conflict);
        }
        if login {
            if role == Role::Phone {
                self.phone_request(string(&req.json()?, "request")?)?;
            }
            self.auth.throttle(peer)?;
            if role != Role::Internet {
                return Ok(Gate::Allowed(Grant(action)));
            }
            self.auth.check_password(&req.json()?)?;
        } else {
            if matches!(action, Action::Identity | Action::Enroll | Action::Exposure) && !local {
                return Err(Fault::OwnerRequired);
            }
            if action == Action::Exposure
                && req.json()?["web_ui_access"] == "internet"
                && !self.auth.enrolled(self.dns.as_deref())?
            {
                return Err(Fault::EnrollmentRequired);
            }
        }
        let rp = auth::security_origin(&audience.host, self.addr.port(), self.dns.as_deref());
        // Permit a one-time local code to end a stream or release a busy
        // application. Other operations during streaming require a passkey.
        let stop = matches!(
            req.path.as_str(),
            "/api/apps/close" | "/api/clients/disconnect"
        );
        let result = self.auth.challenge(
            req,
            audience,
            peer,
            rp.as_deref(),
            action,
            local && (idle || stop),
        )?;
        if login {
            self.auth.success(peer);
        }
        if result.is_none() {
            self.auth
                .audit(role, action, "approved", &actor(peer, id, None))?;
        }
        Ok(match result {
            Some(r) => Gate::Challenge(r),
            None => Gate::Allowed(Grant(action)),
        })
    }

    pub(super) fn management(
        &self,
        req: &Request,
        phone: Option<u16>,
        peer: std::net::IpAddr,
    ) -> Result<Response, Fault> {
        let role = if phone.is_some() {
            Role::Phone
        } else if peer.is_loopback() {
            Role::Local
        } else if self.network_options.web_ui == crate::WebUiAccess::Internet {
            Role::Internet
        } else {
            Role::Lan
        };
        let audience = Audience {
            role,
            host: req.header("host").to_owned(),
            peer: Some(peer),
        };
        let _write = if req.method != "GET" {
            Some(self.operation.lock().map_err(|_| Fault::Unavailable)?)
        } else {
            None
        };
        let result = self.route(req, phone, peer, &audience);
        if req.method != "GET" && req.path.starts_with("/api/") {
            let outcome = match &result {
                Ok(r) if r.status.starts_with("428") => "requested",
                Ok(_) => "completed",
                Err(Fault::RateLimited) => "throttled",
                Err(_) => "denied",
            };
            let principal = actor(
                peer,
                cookie_id(req.header("cookie")),
                req.header("authorization").strip_prefix("Bearer "),
            );
            let action = self.action(req, true).unwrap_or(Action::System);
            if outcome == "throttled"
                || (outcome == "completed"
                    && (action != Action::Preference
                        && (role != Role::Local || action != Action::Login)))
            {
                self.pairing
                    .security_notice
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            if let Err(e) = self.auth.audit(role, action, outcome, &principal) {
                eprintln!("Management audit unavailable ({e})");
            }
        }
        result
    }
}
