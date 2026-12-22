//! Standalone dialect. No host crate, console bundle, privileged resource,
//! ambient file access or assumed plugin identity. Profiles are volatile.
use std::{collections::BTreeMap, sync::Mutex};
use vibeshine_sdk::{
    client::*,
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    session::{Phase, StreamPlan},
    settings::{Field, FieldKind, Schema},
};

#[derive(Default)]
pub struct Workshop {
    profiles: Mutex<BTreeMap<(String, String), bool>>,
    layouts: Mutex<BTreeMap<String, Vec<u8>>>,
    // Optional per-PLAY state belongs entirely to this example. The ring
    // also bounds retained entries if a connection ends without a callback.
    recent: Mutex<std::collections::VecDeque<(String, u64, Json)>>,
}

pub const DESK: u32 = 81234;
pub const DESK_UUID: &str = "37474d06-a6c4-4fad-b967-9c1d9d4a9235";
pub const FEEDBACK: &str = "workshop.feedback";
pub const CHANNEL: &str = "workshop.timing";

fn preference(key: &str, label: &str) -> Field {
    Field::new(key, label, FieldKind::Boolean { default: false })
}

impl Protocol for Workshop {
    fn manifest(&self) -> Manifest {
        let path = "/workshop/v1/profiles/{profile}";
        let mut manifest = Manifest {
            selectors: vec![Selector {
                field: "workshop".into(),
                value: Some("1".into()),
            }],
            announcements: vec![("WorkshopVersion".into(), "1".into())],
            query: [
                "workshop", "appKey", "deskMode", "pane", "from", "length", "ifPlay",
            ]
            .map(String::from)
            .into(),
            remember_on: vec!["workshop.write".into()],
            target_key: Some("appKey".into()),
            display_key: Some("deskMode".into()),
            application: Some(
                Schema::from_fields(
                    "Workshop presentation",
                    [preference("quiet_pad", "Reduce controller rumble")],
                )
                .unwrap(),
            ),
            ..Default::default()
        };
        manifest.device.schema = Some(
            Schema::from_fields(
                "Workshop client",
                [
                    preference("profiles", "Edit profiles"),
                    preference("layout", "Save and retrieve a controller layout"),
                    preference("library", "Browse games and artwork"),
                    preference("panes", "Show the extra desktop"),
                    preference("feedback", "Use timing feedback"),
                    preference("adjust", "Allow live quality changes"),
                    preference("metrics", "Observe picture and packet timing"),
                    preference("inspect_play", "Read this device's live video formats"),
                    preference("protection", "Maintain a 20% repair floor"),
                ],
            )
            .unwrap(),
        );
        for (source, op, field, max_body) in [
            (Source::Get(path.into()), "workshop.read", "profiles", 0),
            (Source::Put(path.into()), "workshop.write", "profiles", 16),
            (Source::Delete(path.into()), "workshop.clear", "profiles", 0),
            (
                Source::Negotiated {
                    channel: CHANNEL.into(),
                    kind: 0x5510,
                    exact_size: Some(12),
                },
                FEEDBACK,
                "feedback",
                12,
            ),
        ] {
            manifest.routes.push(Route {
                source,
                operation: op.into(),
                scope: if op == FEEDBACK {
                    Scope::Connected
                } else {
                    Scope::Paired
                },
                max_body,
                target: Target::Handler,
            });
            manifest.device.rules.push(Rule {
                operation: op.into(),
                field: field.into(),
                require: Check::Equals(true.into()),
            });
        }
        // Different peers use different layouts for the same input.
        // Only the provider interprets these fixed-size reports.
        for (kind, size) in [(0x0201, 32), (0x0201, 70), (0x0108, 4), (0x0108, 6)] {
            manifest.routes.push(Route {
                source: Source::Negotiated {
                    channel: CHANNEL.into(),
                    kind,
                    exact_size: Some(size),
                },
                operation: FEEDBACK.into(),
                scope: Scope::Connected,
                max_body: size,
                target: Target::Handler,
            });
        }
        for (path, op, target) in [
            (
                "/workshop/v1/games",
                "workshop.games",
                Target::Catalog {
                    offset: "from".into(),
                },
            ),
            (
                "/workshop/v1/games/{id}/cover",
                "workshop.cover",
                Target::Cover,
            ),
        ] {
            manifest.device.rules.push(Rule {
                operation: op.into(),
                field: "library".into(),
                require: Check::Equals(true.into()),
            });
            manifest.routes.push(Route {
                source: Source::Get(path.into()),
                operation: op.into(),
                scope: Scope::Paired,
                max_body: 0,
                target,
            });
        }
        for (source, operation, max_body) in [
            (Source::Get("/workshop/v1/layout".into()), "layout.read", 0),
            (
                Source::Get("/workshop/v1/layout/part".into()),
                "layout.part",
                0,
            ),
            (
                Source::Put("/workshop/v1/layout".into()),
                "layout.write",
                MAX_BODY,
            ),
        ] {
            manifest.routes.push(Route {
                source,
                operation: operation.into(),
                scope: Scope::Paired,
                max_body,
                target: Target::Object {
                    headers: Some(Box::new(ObjectHeaders {
                        byte_ranges: operation == "layout.read",
                        request_numbers: if operation == "layout.read" {
                            Vec::new()
                        } else {
                            vec!["X-Workshop-Origin".into()]
                        },
                        response_numbers: vec![
                            "X-Workshop-Origin".into(),
                            "X-Workshop-Offset".into(),
                        ],
                        verify_sha256: (operation == "layout.write")
                            .then(|| "X-Workshop-SHA256".into()),
                        send_sha256: Some("X-Workshop-SHA256".into()),
                        ..Default::default()
                    })),
                    max_reply: MAX_BODY,
                },
            });
            manifest.device.rules.push(Rule {
                operation: operation.into(),
                field: "layout".into(),
                require: Check::Equals(true.into()),
            });
        }
        for (suffix, kind) in [
            ("fec", AdjustmentKind::Fec),
            ("bitrate", AdjustmentKind::Bitrate),
        ] {
            let operation = format!("workshop.{suffix}");
            manifest.device.rules.push(Rule {
                operation: operation.clone(),
                field: "adjust".into(),
                require: Check::Equals(true.into()),
            });
            manifest.routes.push(Route {
                source: Source::Patch(format!("/workshop/v1/live/{suffix}")),
                operation,
                scope: Scope::Connected,
                max_body: 16,
                target: Target::Adjust(kind),
            });
        }
        manifest.device.rules.push(Rule {
            operation: "workshop.swatch".into(),
            field: "layout".into(),
            require: Check::Equals(true.into()),
        });
        manifest.routes.push(Route {
            source: Source::Negotiated {
                channel: "workshop.swatches".into(),
                kind: 0x3003,
                exact_size: None,
            },
            operation: "workshop.swatch".into(),
            scope: Scope::Connected,
            max_body: MAX_PACKET,
            target: Target::Packet {
                max_reply: MAX_PACKET,
            },
        });
        for (operation, source) in [
            ("workshop.frame", Source::FrameSent),
            (
                "workshop.push",
                Source::Interval {
                    channel: "workshop.bandwidth".into(),
                    milliseconds: 1000,
                },
            ),
            (
                "workshop.metrics",
                Source::Get("/workshop/v1/metrics".into()),
            ),
        ] {
            manifest.device.rules.push(Rule {
                operation: operation.into(),
                field: "metrics".into(),
                require: Check::Equals(true.into()),
            });
            manifest.routes.push(Route {
                source,
                operation: operation.into(),
                scope: Scope::Connected,
                max_body: 0,
                target: if operation == "workshop.frame" {
                    Target::Datagrams
                } else {
                    Target::Handler
                },
            });
        }
        // Local policy. A separate default-off device grant and the peer's
        // channel agreement are both required, even when feedback stops.
        manifest.device.rules.push(Rule {
            operation: "workshop.protect".into(),
            field: "protection".into(),
            require: Check::Equals(true.into()),
        });
        manifest.routes.push(Route {
            source: Source::Interval {
                channel: CHANNEL.into(),
                milliseconds: 500,
            },
            operation: "workshop.protect".into(),
            scope: Scope::Connected,
            max_body: 0,
            target: Target::Adjust(AdjustmentKind::Fec),
        });
        manifest.device.rules.push(Rule {
            operation: "workshop.streams".into(),
            field: "inspect_play".into(),
            require: Check::Equals(true.into()),
        });
        manifest.routes.push(Route {
            source: Source::Get("/workshop/v1/streams".into()),
            operation: "workshop.streams".into(),
            scope: Scope::Paired,
            max_body: 0,
            target: Target::LiveStreams,
        });
        manifest.routes.push(Route {
            source: Source::Get("/workshop/v1/live".into()),
            operation: "workshop.status".into(),
            scope: Scope::Connected,
            max_body: 0,
            target: Target::Handler,
        });
        manifest
    }

    fn interpret(&self, r: &Request, _: &Logger, d: &mut Decision) -> Profile {
        let mut profile = Profile {
            active: true,
            remember: r.paired,
            ..Default::default()
        };
        let prepared = r.attributes.get("profiles").is_some_and(|v| v == true)
            && r.device_handle.as_ref().is_some_and(|id| {
                self.profiles
                    .lock()
                    .is_ok_and(|p| p.get(&(id.clone(), "pane".to_owned())) == Some(&true))
            });
        if r.attributes.get("panes").is_some_and(|v| v == true)
            && (prepared || r.fields.get("pane").is_some_and(|v| v == "1"))
        {
            profile.catalog.tiles.push(Tile {
                entry: Entry {
                    id: DESK,
                    uuid: DESK_UUID.into(),
                    name: "Second pane".into(),
                },
                action: TileAction::Desktop,
            });
        }
        if r.attributes.get("layout").is_some_and(|v| v == true) {
            profile.context.insert("layout".into(), true.into());
        }
        if r.attributes.get("feedback").is_some_and(|v| v == true) {
            profile.context.insert("feedback".into(), true.into());
        }
        profile.selection.allow_viewers = true;
        profile.selection.resume_matching = true;
        d.fulfill(profile)
    }

    fn discovery(&self, f: &DiscoveryFacts, _: &Logger, d: &mut Decision) -> Discovery {
        let mut info = Discovery::ordinary(f);
        info.fields.push((
            "WorkshopTiming".into(),
            u8::from(f.available.contains(FEEDBACK)).to_string(),
        ));
        d.fulfill(info)
    }

    fn plan(&self, r: &Launch, _: &Logger, d: &mut Decision) -> Plan {
        let mut plan = Plan::default();
        if r.context.get("layout").is_some_and(|v| v == true) {
            plan.channels.push(Channel {
                name: "workshop.swatches".into(),
                require: vec![Agreement::Exact(Attribute {
                    key: "x-workshop.swatches".into(),
                    value: "1".into(),
                })],
                outputs: vec![Output {
                    operation: "workshop.swatch".into(),
                    kind: 0x3005,
                    max_body: MAX_PACKET,
                    delivery: ControlDelivery::Reliable(9),
                }],
                ..Channel::default()
            });
        }
        if r.context.get("feedback").is_some_and(|v| v == true) {
            plan.channels.push(Channel {
                name: "workshop.bandwidth".into(),
                require: vec![Agreement::Unsigned {
                    key: "x-workshop.budgetKbps".into(),
                    min: 128,
                    max: 500_000,
                }],
                outputs: vec![Output {
                    operation: "workshop.push".into(),
                    kind: 0x3004,
                    max_body: 8,
                    delivery: ControlDelivery::Sequenced(7),
                }],
                ..Channel::default()
            });
            plan.channels.push(Channel {
                name: CHANNEL.into(),
                offer: Some(Attribute {
                    key: "x-workshop.timing".into(),
                    value: "1".into(),
                }),
                require: vec![Agreement::Exact(Attribute {
                    key: "x-workshop.report".into(),
                    value: "1".into(),
                })],
                outputs: vec![Output {
                    operation: FEEDBACK.into(),
                    kind: 0x5542,
                    max_body: 4,
                    delivery: ControlDelivery::Unsequenced,
                }],
            });
        }
        plan.observe_stream = r.attributes.get("quiet_pad").is_some_and(|v| v == true);
        d.fulfill(plan)
    }

    fn stream(&self, update: &StreamUpdate, _: &Logger, d: &mut Decision) -> StreamPlan {
        d.fulfill(StreamPlan {
            rumble_percent: (update.event.phase == Phase::Preparing).then_some(25),
            ..Default::default()
        })
    }

    fn action(&self, r: &ActionRequest, logger: &Logger, d: &mut Decision) -> Action {
        let explain = |d: &mut Decision, cause: &'static str| {
            *d = Decision::explained(
                logger,
                Warning::new(
                    "Workshop request skipped",
                    cause,
                    "This operation has no effect and other requests remain available",
                )
                .for_operation("client.action", FailureAction::Degrade),
            );
        };
        let failed = |d: &mut Decision, cause| {
            explain(d, cause);
            Action::Invalid
        };
        if r.operation == FEEDBACK
            && matches!(r.body.len(), 4 | 6 | 12 | 32 | 70)
            && r.connection.is_some()
            && r.channels.iter().any(|c| c == CHANNEL)
        {
            if let (Some(time), Some(id)) = (r.received_ns, &r.connection) {
                let Ok(mut recent) = self.recent.lock() else {
                    return failed(d, "The example observation store is unavailable");
                };
                if let Some((_, _, sample)) = recent.iter_mut().find(|(key, ..)| key == id) {
                    sample["feedback_ns"] = time.into();
                }
            }
            return d.fulfill(Action::Emit {
                channel: CHANNEL.into(),
                kind: 0x5542,
                body: r.body[..4].to_vec(),
            });
        }
        match r.operation.as_str() {
            "layout.read" | "layout.write" | "layout.part" => {
                let Ok(mut layouts) = self.layouts.lock() else {
                    return failed(d, "The layout cache is unavailable");
                };
                if r.operation == "layout.write" {
                    if r.body.is_empty() || r.body.len() != r.size || r.transfer.is_some() {
                        return failed(d, "Expected a complete controller layout");
                    }
                    if layouts.len() >= 4 && !layouts.contains_key(&r.device_handle) {
                        return failed(d, "The layout cache is full");
                    }
                    layouts.insert(r.device_handle.clone(), r.body.clone());
                }
                let mut response = match layouts.get(&r.device_handle) {
                    Some(bytes) if r.operation == "layout.part" => {
                        let number =
                            |key: &str| r.fields.get(key).and_then(|s| s.parse::<usize>().ok());
                        let (Some(start), Some(length)) = (number("from"), number("length")) else {
                            return failed(d, "Missing layout offset or length");
                        };
                        let Some(part) = start
                            .checked_add(length)
                            .and_then(|end| bytes.get(start..end))
                            .filter(|s| !s.is_empty())
                        else {
                            return failed(d, "The requested part lies outside the saved layout");
                        };
                        let mut reply = Response::new(Content::Binary, part.to_vec());
                        reply
                            .numbers
                            .insert("X-Workshop-Offset".into(), start as u64);
                        reply
                    }
                    Some(bytes) => {
                        if let Some(range) = r.range {
                            let length = bytes.len() as u64;
                            let Some(bounds) = range.resolve(length) else {
                                explain(d, "The requested range misses the saved layout");
                                return Action::Problem {
                                    status: ProblemStatus::RangeNotSatisfiable { length },
                                    body: json!({"error":"outside_layout"}),
                                };
                            };
                            // A client can resume from the end of this bounded read.
                            let first = bounds.start as usize;
                            let end = (bounds.end as usize).min(first + 256 * 1024);
                            Response {
                                status: Success::Partial { length },
                                ..Response::new(Content::Binary, bytes[first..end].to_vec())
                            }
                        } else {
                            Response::new(Content::Binary, bytes.clone())
                        }
                    }
                    None => Response {
                        status: Success::NoContent,
                        ..Response::text("")
                    },
                };
                if let Some(origin) = r.numbers.get("X-Workshop-Origin") {
                    response.numbers.insert("X-Workshop-Origin".into(), *origin);
                }
                return d.fulfill(Action::Respond(response));
            }
            "workshop.games" => {
                return match r.catalog.as_ref() {
                    Some(page) => {
                        d.fulfill(Action::Respond(Response::json(&serde_json::json!(page))))
                    }
                    None => failed(d, "No approved library page was supplied"),
                };
            }
            "workshop.cover" => {
                return match r.parameters.get("id").and_then(|v| v.parse().ok()) {
                    Some(id) => d.fulfill(Action::Cover(id)),
                    None => failed(d, "Expected a numeric game identifier"),
                };
            }
            "workshop.swatch" => {
                if r.body.is_empty() {
                    return d.fulfill(Action::Idle);
                }
                if r.body.len() != r.size || !r.size.is_multiple_of(4) {
                    return failed(d, "Expected a whole number of four-byte pixels");
                }
                let mut pixels = r.body.clone();
                for pixel in pixels.as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                }
                return d.fulfill(Action::Emit {
                    channel: "workshop.swatches".into(),
                    kind: 0x3005,
                    body: pixels,
                });
            }
            "workshop.protect" => {
                return d.fulfill(match r.tuning {
                    Some(t)
                        if t.last_change != ChangeStatus::Pending
                            && t.fec_percent.is_some_and(|n| n < 20) =>
                    {
                        Action::Adjust(Adjustment::Fec(20))
                    }
                    _ => Action::Idle,
                });
            }
            "workshop.frame" | "workshop.push" | "workshop.metrics" => {
                let Some(id) = &r.connection else {
                    return failed(d, "A connection is required");
                };
                let Ok(mut recent) = self.recent.lock() else {
                    return failed(d, "The example observation store is unavailable");
                };
                let pos = recent.iter().position(|(key, ..)| key == id);
                if r.operation == "workshop.frame" {
                    let (Some(frame), Some(first), Some(last)) =
                        (r.frame, r.datagrams.first(), r.datagrams.last())
                    else {
                        return failed(d, "The submitted packet details are missing");
                    };
                    if !r.body.is_empty() || r.size != 0 || r.transfer.is_some() {
                        return failed(d, "Unexpected transport data in a picture observation");
                    }
                    let count = pos
                        .and_then(|i| recent.remove(i))
                        .map_or(1, |(_, n, _)| n.saturating_add(1));
                    let report = json!({
                        "observed": count,
                        "last": frame,
                        "client_budget_kbps": r.negotiated.get("x-workshop.budgetKbps"),
                        "udp_bytes": r.datagrams.iter().map(|p| u64::from(p.udp_bytes)).sum::<u64>(),
                        "repair": r.datagrams.iter().filter(|p| p.repair).count(),
                        "datagrams": r.datagrams.len(),
                        "keyframe": first.keyframe,
                        "begin_ns": first.begin_ns,
                        "end_ns": last.end_ns,
                    });
                    recent.push_front((id.clone(), count, report));
                    recent.truncate(64);
                    return d.fulfill(Action::Idle);
                }
                let sample = pos.map(|i| &recent[i]);
                if r.operation == "workshop.push" {
                    return d.fulfill(match sample {
                        Some((_, count, _)) => Action::Emit {
                            channel: "workshop.bandwidth".into(),
                            kind: 0x3004,
                            body: count.to_le_bytes().to_vec(),
                        },
                        None => Action::Idle,
                    });
                }
                let report = sample.map(|(_, _, report)| report);
                return d.fulfill(Action::Respond(Response::json(&serde_json::json!(report))));
            }
            "workshop.streams" => {
                // The wire schema and counts belong to this worker.
                let body = json!({"active": r.streams.len(), "streams": r.streams});
                return d.fulfill(Action::Respond(Response::json(&body)));
            }
            "workshop.status" => {
                let mut status = json!(r.tuning);
                if status.is_object() {
                    status["play"] = json!(r.connection);
                }
                return d.fulfill(Action::Respond(Response::json(&status)));
            }
            "workshop.bitrate" | "workshop.fec" => {
                let proposal = if r.operation == "workshop.bitrate" {
                    serde_json::from_slice(&r.body).map(Adjustment::Bitrate)
                } else {
                    serde_json::from_slice(&r.body).map(Adjustment::Fec)
                };
                let Ok(adjustment) = proposal else {
                    return failed(d, "A numeric tuning value is required");
                };
                let Some(play) = r.fields.get("ifPlay") else {
                    return d.fulfill(Action::Adjust(adjustment));
                };
                if r.connection.as_ref() != Some(play) {
                    explain(d, "This request targets a different connection");
                    return Action::Problem {
                        status: ProblemStatus::Conflict,
                        body: json!({"error":"play_changed"}),
                    };
                }
                if let Adjustment::Fec(percent) = adjustment
                    && r.tuning.as_ref().and_then(|t| t.fec_percent) == Some(percent)
                {
                    return d.fulfill(Action::Respond(Response::json(&json!({"changed":false}))));
                }
                let response = if matches!(adjustment, Adjustment::Fec(_)) {
                    let mut r = Response::json(&json!({"queued": adjustment}));
                    r.status = Success::Accepted;
                    r
                } else {
                    Response::json(&json!({"applied": adjustment}))
                };
                return d.fulfill(Action::AdjustAndRespond {
                    adjustment,
                    response,
                });
            }
            _ => (),
        }
        let Some(name) = r.parameters.get("profile") else {
            return failed(d, "The profile identifier is missing");
        };
        let Ok(mut profiles) = self.profiles.lock() else {
            return failed(d, "The profile cache is unavailable");
        };
        let key = (r.device_handle.clone(), name.clone());
        match r.operation.as_str() {
            "workshop.read" => {
                let enabled = profiles.get(&key).copied().unwrap_or_default();
                let mut response =
                    Response::json(&serde_json::json!({"profile":name,"enabled":enabled}));
                response.etag = Some(format!("enabled-{}", u8::from(enabled)));
                d.fulfill(Action::Respond(response))
            }
            "workshop.write" => {
                let Ok(enabled) = serde_json::from_slice::<bool>(&r.body) else {
                    return failed(d, "Expected a JSON boolean");
                };
                if profiles.len() >= 64 && !profiles.contains_key(&key) {
                    return failed(d, "The profile cache is full");
                }
                profiles.insert(key, enabled);
                d.fulfill(Action::Respond(Response::json(&enabled.into())))
            }
            "workshop.clear" => {
                profiles.remove(&key);
                let mut response = Response::text("");
                response.status = Success::NoContent;
                d.fulfill(Action::Respond(response))
            }
            _ => failed(d, "No handler accepts this request"),
        }
    }
}

pub fn main() -> Result<(), Box<dyn std::error::Error>> {
    vibeshine_sdk::client::worker::router(Workshop::default())?.publish()?;
    Ok(())
}
