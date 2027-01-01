"""Build a disposable native test crate from this SDK and the packaged worker.
No installation, operator enrollment, listening socket, host or capture device.
Usage: python3 prepare.py NEW_DIRECTORY PATH_TO_BUILT_CONSOLE_TRANSPORT
"""
import sys, shutil
from pathlib import Path

base = Path(__file__).resolve().parent.parent
out = Path(sys.argv[1])
image = Path(sys.argv[2])
assert image.is_file()
out.mkdir()
(out / "src").mkdir()
win = next(line for line in (base/"Cargo.toml").read_text().splitlines() if line.startswith("windows-sys = "))
(out / "Cargo.toml").write_text(f"""[workspace]
[package]
name="native-console-check"
edition="2024"
version="0.1.0"
[profile.release]
strip="symbols"
[dependencies]
serde={{version="1",features=["derive"]}}
serde_json="1"
[target.'cfg(windows)'.dependencies]
{win}
[target.'cfg(target_os="macos")'.dependencies]
rustix={{version="1.1",features=["process","thread"]}}
libc="0.2"
""")
shutil.copyfile(image,out/"console-transport")
(out/"build.rs").write_text('fn main(){std::fs::copy("console-transport", std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("console-transport")).unwrap();}')
for file in ["admin/transport_windows.rs","admin/operator.rs","admin/operator/windows.rs","admin/operator/macos.rs","desktop_identity.rs"]:
    dst=out/"src"/file.removeprefix("admin/")
    dst.parent.mkdir(exist_ok=True)
    shutil.copyfile(base/"src"/file,dst)
shutil.copyfile(base/"console-transport/src/protocol.rs",out/"src/protocol.rs")
def part(text,first,end):
    start=text.index(first)
    return text[start:text.index(end,start)]
transport=(base/"src/admin/transport.rs").read_text()
profile=(base/"src/moonlight/library/windows/process/profile.rs").read_text()
# Use the exact OS-specific launch and token functions. Only the unused
# alternative provider's type is reduced to its two referenced fields.
profile_body=(part(profile,"use std::{","use streaming_host_sdk")+
              part(profile,"use windows_sys::","pub(in crate")+
              "pub(super) struct Profile{token:OwnedHandle,inherit_identity:bool}\n"+
              part(profile,"fn unavailable()","impl Profile")+
              part(profile,"fn session_field","fn environment("))
(out/"src/profile.rs").write_text(profile_body)
(out/"src/lib.rs").write_text("""#![allow(unused_imports,dead_code)]
use std::io::{self,Read,Write};
mod protocol;
use protocol::{invalid,Tag};
mod operator;
#[cfg(windows)]
mod profile;
#[cfg(target_os="macos")]
mod desktop_identity;
""" + part(transport,"#[cfg(unix)]","fn public(").replace("super::super::isolated", "crate::isolated")
    + part(transport,"fn ready()", "pub(super) struct Connection").replace("pub(super) fn probe","fn probe")
    + (base/"native-qualification/tests.rs").read_text())
