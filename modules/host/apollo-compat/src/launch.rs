use super::*;
use vibeshine_sdk::settings::Values;

pub fn parse_mode(value: &str) -> Option<DisplayMode> {
    let mut parts = value.split('x');
    let digits = |s: &str| {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u32>().ok())
            .flatten()
    };
    let width = digits(parts.next()?)?;
    let height = digits(parts.next()?)?;
    let rate = parts.next()?;
    if parts.next().is_some() || width == 0 || height == 0 {
        return None;
    }
    let refresh_millihz = if let Some((whole, fraction)) = rate.split_once('.') {
        if fraction.len() > 3 {
            return None;
        }
        digits(whole)?
            .checked_mul(1000)?
            .checked_add(digits(fraction)? * 10u32.pow(3 - fraction.len() as u32))?
    } else {
        let rate = digits(rate)?;
        if rate < 1000 { rate * 1000 } else { rate }
    };
    (1000..=999_999)
        .contains(&refresh_millihz)
        .then_some(DisplayMode {
            width,
            height,
            refresh_millihz,
        })
}

/// Artemis can send millihertz in both HTTP and SDP. Its FPS cap and
/// Warp modes change the decoder maximum independently of display timing.
#[derive(Clone, Copy, Debug)]
pub struct Pacing {
    pub launch_millihz: u32,
    pub active: bool,
    pub limit_framerate: bool,
}

impl Pacing {
    /// Precompute equivalent integer, capped and multiplied decoder rates.
    /// The media thread evaluates these bounded ranges without IPC.
    pub fn rules(self) -> Vec<RateRule> {
        let nominal = self.launch_millihz;
        if !(14_500..=120_499).contains(&nominal) {
            return Vec::new();
        }
        let rounded = (nominal + 500) / 1000;
        if !self.active {
            return vec![RateRule {
                minimum_millihz: (nominal - 500).max(rounded * 1000 - 500).max(15000),
                maximum_millihz: (nominal + 500).min(rounded * 1000 + 499).min(120000),
                encoding: EncodingRate::Announced,
                budget_multiplier: 1,
                fractional_only: true,
            }];
        }
        let encoding = if self.limit_framerate {
            EncodingRate::Fixed(nominal)
        } else {
            EncodingRate::PreferAnnounced { otherwise: nominal }
        };
        let mut rules = Vec::new();
        for factor in 1..=4 {
            let range = RateRule {
                minimum_millihz: nominal * factor - 500,
                maximum_millihz: nominal * factor + 500,
                encoding,
                budget_multiplier: factor as u8,
                fractional_only: false,
            };
            rules.push(range);
            for cap in 0..=if rounded >= 50 { 4 } else { 0 } {
                let exact = (rounded - cap) * 1000 * factor;
                if !(range.minimum_millihz..=range.maximum_millihz).contains(&exact) {
                    rules.push(RateRule {
                        minimum_millihz: exact,
                        maximum_millihz: exact,
                        ..range
                    });
                }
            }
        }
        rules
    }
}

pub(super) fn plan(facts: &Launch, logger: &Logger, decision: &mut Decision) -> Plan {
    let settings = &facts.context;
    let mut plan = Plan {
        rates: Pacing {
            launch_millihz: facts.requested.refresh_millihz,
            active: facts.active,
            limit_framerate: flag(settings, "limit_framerate"),
        }
        .rules(),
        variables: bindings(settings),
        unnamed_device: Some("ApolloDisplay".into()),
        ..Plan::default()
    };
    if !facts.active {
        // An encrypted shortcut can arrive on a previously ordinary stream.
        // Its environment must reflect the unmodified launch.
        return decision.fulfill(plan);
    }
    let app = &facts.preferences;
    let mut display = facts.requested;
    if !facts.device.display_mode.is_empty() {
        if let Some(saved) = parse_mode(&facts.device.display_mode).filter(|m| {
            (320..=8192).contains(&m.width)
                && (240..=8192).contains(&m.height)
                && m.width.is_multiple_of(2)
                && m.height.is_multiple_of(2)
        }) {
            display = saved;
        } else {
            *decision = Decision::explained(
                logger,
                Warning::new(
                    "Apollo display override unavailable",
                    "The paired display mode is invalid",
                    "The host uses the requested display mode",
                )
                .for_operation("client.plan", FailureAction::UseFallback),
            );
        }
    }
    let scale = app.scale_factor.filter(|&f| f != 100).unwrap_or_else(|| {
        facts
            .fields
            .get("scaleFactor")
            .map_or(100, |v| v.parse().unwrap_or(0))
    });
    if let Some(scaled) = display.scaled(scale) {
        display = scaled;
        plan.scale_percent = Some(scale);
    } else {
        *decision = Decision::explained(
            logger,
            Warning::new(
                "Apollo render scaling unavailable",
                "The scale is malformed or outside the display size limits",
                "The host requests unscaled display dimensions",
            )
            .for_operation("client.plan", FailureAction::UseFallback),
        );
    }
    plan.display = Some(display);
    if flag(settings, "double_refreshrate") {
        plan.virtual_refresh_millihz = Some(display.refresh_millihz.saturating_mul(2));
    }
    plan.isolate = flag(settings, "isolated_virtual_display_option");
    plan.virtual_display = (facts.tile == Some(TileAction::VirtualDesktop)
        || flag(settings, "headless_mode")
        || app.virtual_display
        || facts.device.prefer_virtual
        || facts.virtual_display == Some(true))
    .then_some(true);
    if app.use_app_identity {
        plan.identity = if app.per_client_app_identity {
            Identity::DeviceApplication
        } else {
            Identity::Application
        };
    }
    plan.actions = true;
    plan.gamepad = app.gamepad;
    if decision.explanation().is_none() {
        decision.fulfill(());
    }
    plan
}

/// Describe script names only. Core resolves the values from the actual
/// selected application and device after validating the entire plan.
fn bindings(settings: &Values) -> Vec<Variable> {
    use Property::*;
    let mut variables = Vec::new();
    for (suffix, value) in [
        ("APP_ID", AppId),
        ("APP_NAME", AppName),
        ("CLIENT_WIDTH", Width),
        ("CLIENT_HEIGHT", Height),
        ("CLIENT_FPS", FrameRate),
        ("CLIENT_HDR", Hdr),
        ("CLIENT_GCMAP", GamepadMap),
        ("CLIENT_HOST_AUDIO", HostAudio),
        ("CLIENT_ENABLE_SOPS", Optimize),
        ("CLIENT_AUDIO_CONFIGURATION", AudioConfiguration),
        ("CLIENT_AUDIO_SURROUND_PARAMS", Surround),
    ] {
        variables.push(Variable {
            name: format!("APOLLO_{suffix}"),
            value,
        });
        variables.push(Variable {
            name: format!("SUNSHINE_{suffix}"),
            value: if suffix == "CLIENT_FPS" && flag(settings, "envvar_compatibility_mode") {
                RoundedFrameRate
            } else {
                value
            },
        });
    }
    for (suffix, value) in [
        ("APP_UUID", AppUuid),
        ("APP_STATUS", AppStatus),
        ("CLIENT_UUID", ClientId),
        ("CLIENT_NAME", ClientName),
        ("CLIENT_RENDER_WIDTH", Width),
        ("CLIENT_RENDER_HEIGHT", Height),
        ("CLIENT_SCALE_FACTOR", ScalePercent),
    ] {
        variables.push(Variable {
            name: format!("APOLLO_{suffix}"),
            value,
        });
    }
    variables
}
