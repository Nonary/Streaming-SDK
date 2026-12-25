/// The classification assigned to a registered reason. Policy derives the effective
/// classification of an individual audit event from its evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Classification {
    Critical,
    SecurityPolicy,
    Warning,
    Informational,
}

macro_rules! reasons {
    ($($reason:ident => ($code:literal, $class:ident, $summary:literal)),+ $(,)?) => {
        /// Registered conditions with permanent wire and audit codes.
        #[non_exhaustive]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum ReasonCode {
            $($reason),+
        }

        impl ReasonCode {
            pub const ALL: &'static [Self] = &[$(Self::$reason),+];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$reason => $code),+
                }
            }

            /// Log-safe description. The permanent code remains the wire and audit identifier.
            pub const fn summary(self) -> &'static str {
                match self {
                    $(Self::$reason => $summary),+
                }
            }

            pub const fn classification(self) -> Classification {
                match self {
                    $(Self::$reason => Classification::$class),+
                }
            }

            pub fn from_code(code: &str) -> Option<Self> {
                match code {
                    $($code => Some(Self::$reason),)+
                    _ => None,
                }
            }
        }
    };
}

reasons! {
    AuthInvalid => ("AUTH_INVALID", SecurityPolicy, "Authentication failed"),
    AuthorizationDenied => ("AUTHORIZATION_DENIED", SecurityPolicy, "Network policy does not permit this operation"),
    EncryptionRequired => ("ENCRYPTION_REQUIRED", SecurityPolicy, "The stream requires encryption"),
    HttpInvalidRequest => ("HTTP_INVALID_REQUEST", SecurityPolicy, "The HTTP request is missing valid framing or required parameters"),
    RtspInvalidFrame => ("RTSP_INVALID_FRAME", SecurityPolicy, "The RTSP frame was invalid"),
    RtspDeadlineExceeded => ("RTSP_DEADLINE_EXCEEDED", SecurityPolicy, "The RTSP exchange exceeded its deadline"),
    ControlDeadlineExceeded => ("CONTROL_DEADLINE_EXCEEDED", SecurityPolicy, "The control connection missed its deadline"),
    CaptureNoViableBackend => ("CAPTURE_NO_VIABLE_BACKEND", Critical, "No compatible capture backend is available"),
    InputNoViableBackend => ("INPUT_NO_VIABLE_BACKEND", Critical, "No compatible input backend is available"),
    EncoderNoViableBackend => ("ENCODER_NO_VIABLE_BACKEND", Critical, "No compatible encoder is available"),
    StreamCapacityExhausted => ("STREAM_CAPACITY_EXHAUSTED", Critical, "All stream slots are in use"),
    VideoProbeDeadlineExceeded => ("VIDEO_PROBE_DEADLINE_EXCEEDED", Critical, "The video probe missed its deadline"),
    ApplicationExitedUnsuccessfully => ("APPLICATION_EXITED_UNSUCCESSFULLY", Critical, "The application exited with an error"),
    StreamProfileIncompatible => ("STREAM_PROFILE_INCOMPATIBLE", Critical, "The requested stream profile is incompatible"),
    StreamTargetUnavailable => ("STREAM_TARGET_UNAVAILABLE", Critical, "The stream target is unavailable"),
    StreamPrerequisiteUnavailable => ("STREAM_PREREQUISITE_UNAVAILABLE", Critical, "A required part of this launch is unavailable"),
    StreamPreparationDeadlineExceeded => ("STREAM_PREPARATION_DEADLINE_EXCEEDED", Critical, "The launch could not finish preparation within its deadline"),
    StreamPreparationPending => ("STREAM_PREPARATION_PENDING", Warning, "Stream preparation is still in progress"),
    ApplicationLaunchFailed => ("APPLICATION_LAUNCH_FAILED", Warning, "The application could not start"),
    PluginCleanupFailed => ("PLUGIN_CLEANUP_FAILED", Warning, "Plugin cleanup did not finish successfully"),
    PluginInitFailed => ("PLUGIN_INIT_FAILED", Warning, "The plugin could not initialize"),
    DisplayConfigFailed => ("DISPLAY_CONFIG_FAILED", Warning, "The display configuration could not be applied"),
    HdrUnavailable => ("HDR_UNAVAILABLE", Warning, "HDR is unavailable"),
    VrrUnavailable => ("VRR_UNAVAILABLE", Warning, "Variable refresh rate is unavailable"),
    OptionUnsupported => ("OPTION_UNSUPPORTED", Warning, "The requested option is unsupported"),
    PerformanceDegraded => ("PERFORMANCE_DEGRADED", Warning, "Performance fell below the requested level"),
    PluginNetworkIoFailed => ("PLUGIN_NETWORK_IO_FAILED", Warning, "The plugin network operation encountered an I/O error"),
    PluginNetworkAuthorized => ("PLUGIN_NETWORK_AUTHORIZED", Informational, "Network access granted"),
    SessionEndedNormally => ("SESSION_ENDED_NORMALLY", Informational, "Session ended normally"),
}
