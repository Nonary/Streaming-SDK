//! One inherited private channel, one TLS handshake, one typed request.
//! Peer, role, policy, authorization decisions and private keys never enter
//! this protocol. The broker reconstructs the operation from this closed set.
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
};
pub const RECORD: usize = 65536;
pub const HEAD: usize = 16384;
pub const BODY: usize = 2 * 1024 * 1024;
pub const METADATA: usize = HEAD * 6 + 512;
pub const HEADER_NAMES: &[&str] = &[
    "host",
    "origin",
    "content-type",
    "authorization",
    "cookie",
    "if-match",
    "user-agent",
    "x-csrf-token",
    "x-owner-challenge",
    "x-owner-proof",
    "x-owner-code",
];
#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(u8)]
pub enum Tag {
    Ready = 1,
    Identities,
    Receive,
    Send,
    Sign,
    Signature,
    Call,
    Payload,
    Invalid,
    Eof,
    Reply,
    Ack,
    Close,
    Closed,
    Failure,
}
impl Tag {
    fn from_byte(value: u8) -> io::Result<Self> {
        use Tag::*;
        [
            Ready, Identities, Receive, Send, Sign, Signature, Call, Payload, Invalid, Eof, Reply,
            Ack, Close, Closed, Failure,
        ]
        .into_iter()
        .find(|t| *t as u8 == value)
        .ok_or_else(invalid)
    }
}
pub fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid console transport message",
    )
}
pub fn write(out: &mut impl Write, tag: Tag, data: &[u8]) -> io::Result<()> {
    let len = u32::try_from(data.len()).map_err(|_| invalid())?;
    out.write_all(&[tag as u8])?;
    out.write_all(&len.to_be_bytes())?;
    out.write_all(data)?;
    out.flush()
}
pub fn read(input: &mut impl Read, max: usize) -> io::Result<(Tag, Vec<u8>)> {
    let mut h = [0u8; 5];
    input.read_exact(&mut h)?;
    let tag = Tag::from_byte(h[0])?;
    let n = u32::from_be_bytes(h[1..].try_into().unwrap()) as usize;
    if n > max {
        return Err(invalid());
    }
    let mut data = vec![0; n];
    input.read_exact(&mut data)?;
    Ok((tag, data))
}
pub fn expect(input: &mut impl Read, want: Tag, max: usize) -> io::Result<Vec<u8>> {
    let (tag, v) = read(input, max)?;
    if tag != want {
        return Err(invalid());
    }
    Ok(v)
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub domain: Option<String>,
    pub certificates: Vec<Vec<u8>>,
    pub schemes: Vec<u16>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sign {
    pub sni: Option<String>,
    pub scheme: u16,
    pub message: Vec<u8>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub operation: Operation,
    pub query: String,
    pub headers: HashMap<String, String>,
    pub length: usize,
}
macro_rules! operations {
    ($($name:ident => ($method:literal,$path:literal),)*) => {
        #[derive(Serialize,Deserialize,Debug)]
        pub enum Operation {
            $($name,)*
            Static(String), Cover(String), Restore(String), RemoveApplication(String),
            RevokeSession(String), RevokeToken(String), EditProvider(String),
            ReadHistory(String), DeleteHistory(String), Missing,
        }
        impl Operation {
            #[allow(dead_code)]
            pub fn from_http(method:&str,path:&str)->Self {
                match (method,path) {
                    $(($method,$path)=>Self::$name,)*
                    ("GET",s) if !s.starts_with("/api/")=>Self::Static(s.into()),
                    ("GET",s) if s.starts_with("/api/apps/") && s.ends_with("/cover") && s.len()>16 =>Self::Cover(s[10..s.len()-6].into()),
                    ("POST",s) if s.starts_with("/api/apps/system/") && s.ends_with("/restore") && s.len()>25=>Self::Restore(s[17..s.len()-8].into()),
                    ("DELETE",s) if s.starts_with("/api/apps/")=>Self::RemoveApplication(s[10..].into()),
                    ("DELETE",s) if s.starts_with("/api/auth/sessions/")=>Self::RevokeSession(s[19..].into()),
                    ("DELETE",s) if s.starts_with("/api/token/")=>Self::RevokeToken(s[11..].into()),
                    ("PUT",s) if s.starts_with("/api/plugins/settings/")=>Self::EditProvider(s[22..].into()),
                    ("GET",s) if s.starts_with("/api/history/sessions/")=>Self::ReadHistory(s[22..].into()),
                    ("DELETE",s) if s.starts_with("/api/history/sessions/")=>Self::DeleteHistory(s[22..].into()),
                    _=>Self::Missing,
                }
            }
            #[allow(dead_code)] // Only the host maps a typed operation back to its canonical route.
            pub fn route(self)->io::Result<(&'static str,String)> {
                let key=|s:String| if s.is_empty() || s.len()>512 || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) || s.starts_with('.') {Err(invalid())} else {Ok(s)};
                Ok(match self {
                    $(Self::$name=>($method,$path.to_owned()),)*
                    Self::Static(s) if s.starts_with('/') && !s.starts_with("/api/") && !s.contains(['?','#','\\']) && !s.chars().any(char::is_control)=>("GET",s),
                    Self::Cover(s)=>("GET",format!("/api/apps/{}/cover",key(s)?)),
                    Self::Restore(s)=>("POST",format!("/api/apps/system/{}/restore",key(s)?)),
                    Self::RemoveApplication(s)=>("DELETE",format!("/api/apps/{}",key(s)?)),
                    Self::RevokeSession(s)=>("DELETE",format!("/api/auth/sessions/{}",key(s)?)),
                    Self::RevokeToken(s)=>("DELETE",format!("/api/token/{}",key(s)?)),
                    Self::EditProvider(s)=>("PUT",format!("/api/plugins/settings/{}",key(s)?)),
                    Self::ReadHistory(s)=>("GET",format!("/api/history/sessions/{}",key(s)?)),
                    Self::DeleteHistory(s)=>("DELETE",format!("/api/history/sessions/{}",key(s)?)),
                    Self::Missing=>("GET","/api/unknown".to_owned()),
                    _=>return Err(invalid()),
                })
            }
        }
    };
}
operations! {
    GetApps => ("GET","/api/apps"),
    PostApps => ("POST","/api/apps"),
    PostAppsClose => ("POST","/api/apps/close"),
    PostAppsDelete => ("POST","/api/apps/delete"),
    PostAppsLaunch => ("POST","/api/apps/launch"),
    PostAppsPurgeAutosync => ("POST","/api/apps/purge_autosync"),
    PostAppsReorder => ("POST","/api/apps/reorder"),
    PostAuthLogin => ("POST","/api/auth/login"),
    PostAuthLogout => ("POST","/api/auth/logout"),
    GetAuthSessions => ("GET","/api/auth/sessions"),
    GetAuthStatus => ("GET","/api/auth/status"),
    GetBrowse => ("GET","/api/browse"),
    PostCaptureCheck => ("POST","/api/capture/check"),
    PostClientsDisconnect => ("POST","/api/clients/disconnect"),
    GetClientsDisplayLayout => ("GET","/api/clients/display-layout"),
    PutClientsDisplayLayout => ("PUT","/api/clients/display-layout"),
    GetClientsHdrProfiles => ("GET","/api/clients/hdr-profiles"),
    GetClientsList => ("GET","/api/clients/list"),
    PostClientsUnpair => ("POST","/api/clients/unpair"),
    PostClientsUnpairAll => ("POST","/api/clients/unpair-all"),
    PostClientsUpdate => ("POST","/api/clients/update"),
    GetConfig => ("GET","/api/config"),
    PatchConfig => ("PATCH","/api/config"),
    PostConfig => ("POST","/api/config"),
    GetConfigLocale => ("GET","/api/configLocale"),
    GetCoreUpdates => ("GET","/api/core-updates"),
    PostCoreUpdates => ("POST","/api/core-updates"),
    PostCoversUpload => ("POST","/api/covers/upload"),
    GetCsrfToken => ("GET","/api/csrf-token"),
    GetDiagnostics => ("GET","/api/diagnostics"),
    GetDisplayDevices => ("GET","/api/display-devices"),
    GetDisplayGoldenStatus => ("GET","/api/display/golden_status"),
    GetDrivers => ("GET","/api/drivers"),
    GetFrameLimiterStatus => ("GET","/api/frame-limiter/status"),
    GetHealthCrashdump => ("GET","/api/health/crashdump"),
    GetHealthVigem => ("GET","/api/health/vigem"),
    GetHealthVulkanHdrLayer => ("GET","/api/health/vulkan-hdr-layer"),
    GetHistorySessions => ("GET","/api/history/sessions"),
    GetHostInfo => ("GET","/api/host/info"),
    GetHostStats => ("GET","/api/host/stats"),
    GetLogs => ("GET","/api/logs"),
    GetLogsExport => ("GET","/api/logs/export"),
    GetLogsExportCrash => ("GET","/api/logs/export_crash"),
    GetLogsExportCrashManifest => ("GET","/api/logs/export_crash/manifest"),
    GetLosslessScalingStatus => ("GET","/api/lossless_scaling/status"),
    PostLutrisForceSync => ("POST","/api/lutris/force_sync"),
    GetLutrisGames => ("GET","/api/lutris/games"),
    GetLutrisStatus => ("GET","/api/lutris/status"),
    GetMetadata => ("GET","/api/metadata"),
    PostOtp => ("POST","/api/otp"),
    GetPairingPending => ("GET","/api/pairing/pending"),
    PostPairingQr => ("POST","/api/pairing/qr"),
    PostPassword => ("POST","/api/password"),
    PostPin => ("POST","/api/pin"),
    GetPlayniteCategories => ("GET","/api/playnite/categories"),
    GetPlayniteGames => ("GET","/api/playnite/games"),
    GetPlayniteStatus => ("GET","/api/playnite/status"),
    GetPluginsPermissions => ("GET","/api/plugins/permissions"),
    PutPluginsPermissions => ("PUT","/api/plugins/permissions"),
    GetPluginsSettings => ("GET","/api/plugins/settings"),
    GetPluginsUpdates => ("GET","/api/plugins/updates"),
    PostPluginsUpdates => ("POST","/api/plugins/updates"),
    PutPluginsUpdates => ("PUT","/api/plugins/updates"),
    PostRestart => ("POST","/api/restart"),
    GetRtspSessions => ("GET","/api/rtsp/sessions"),
    GetRtssStatus => ("GET","/api/rtss/status"),
    GetRtxHdrRuntime => ("GET","/api/rtx-hdr/runtime"),
    GetSecurity => ("GET","/api/security"),
    PostSecurityCodes => ("POST","/api/security/codes"),
    PostSecurityEnroll => ("POST","/api/security/enroll"),
    GetSecurityEvents => ("GET","/api/security/events"),
    PostSecurityPhone => ("POST","/api/security/phone"),
    PostSecurityRecover => ("POST","/api/security/recover"),
    PostSecurityReset => ("POST","/api/security/reset"),
    PostSecurityRevokeAll => ("POST","/api/security/revoke-all"),
    GetServiceStartup => ("GET","/api/service/startup"),
    PostServiceStartup => ("POST","/api/service/startup"),
    GetSessionStatus => ("GET","/api/session/status"),
    PostSteamForceSync => ("POST","/api/steam/force_sync"),
    GetSteamGames => ("GET","/api/steam/games"),
    GetSteamStatus => ("GET","/api/steam/status"),
    PostToken => ("POST","/api/token"),
    GetTokenRoutes => ("GET","/api/token/routes"),
    GetTokens => ("GET","/api/tokens"),
    GetVigembusStatus => ("GET","/api/vigembus/status"),
    GetWebrtcCapabilities => ("GET","/api/webrtc/capabilities"),
    GetWebrtcSessions => ("GET","/api/webrtc/sessions"),
}
