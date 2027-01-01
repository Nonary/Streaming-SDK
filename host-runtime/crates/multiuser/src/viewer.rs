//! The host runs the launcher. The remote device only needs a streaming client.
use streaming_host_sdk::settings::{Field, FieldKind, Reader};

const UUID: &str = "4577649f-0b9c-4fca-9ac9-55b6aa057629";
const NAME: &str = "Tsuki";
const ENABLE: &str = "tsuki_as_a_service";
const PATH: &str = "tsuki_launcher_path";

pub fn fields() -> [Field; 2] {
    [
        Field::new(ENABLE,"Tsuki as a Service",FieldKind::Boolean{default:false}).with_description("Add Tsuki to paired clients’ app lists. On devices without a Tsuki build, open it in a compatible streaming client. Tsuki runs on this host and launches games on an isolated desktop. You can use Tsuki UI plugins and extra renderers. Input plugins and stats overlays are less useful because they run on the host and cannot see everything happening on the device."),
        Field::new(PATH,"Tsuki launcher path",FieldKind::Text{default:String::new(),max_length:2048}).with_description("Enter the absolute path to the trusted Tsuki launcher on this host, without arguments. Enable GameStream and Multiseat in that copy of Tsuki. Refresh the client’s app list after saving."),
    ]
}
pub fn launcher(settings: Reader) -> streaming_host_sdk::session::LocalViewer {
    streaming_host_sdk::session::LocalViewer {
        uuid: UUID,
        name: NAME,
        switch: "--amaterasu-service",
        executable: std::sync::Arc::new(move || {
            let snapshot = settings.snapshot().ok()?;
            if !snapshot.get::<bool>(ENABLE).ok()? {
                return None;
            }
            snapshot.get(PATH).ok()
        }),
    }
}
