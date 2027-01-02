# Linux Multiuser

The optional `multiuser` feature registers the Linux provider on hosts configured with `VIBESHINE_MULTIUSER=1`. Leave the variable unset or set it to `0` to omit all seat advertisements. The host's ordinary pairing, launch grants, device preferences and session generation checks apply. Tsuki shows **Launch in isolated session** in game options after refreshing the paired library. The standard Play, Resume and Quit actions retain their existing routes.

## Components

* The console registers the provider's exclusive launch selector and status. On an authorized launch the SDK passes the paired device ID, negotiated mode, controller mask and provider settings to the worker factory. The console retains its pairing database, profile lock and display lease.
* The worker runs a private KWin compositor and Xwayland, session bus and audio server as the host user. Each pairing has a separate write layer under `~/.local/state/amaterasu/linux-seats`. This separates desktop sessions under one account. Only run trusted applications. Steam uses a private profile, and game writes and saves can differ from the console.
* Capture and input are registered together. Reopening capture uses the same private display. The display service assigns a dedicated DRM card and the capture broker verifies the lease. A worker cannot select a console connector.
* Linux x86-64 builds expose the SDK module `host.session.seats` with contract `linux-seat-worker/1`. The release builder wraps the worker executable in a `LINUX-SEAT-1` line followed by the ELF bytes. Each new desktop selects a signed worker or uses the bundled worker if none was selected. An invalid selected worker fails that launch. An existing desktop keeps its original worker. The host adapter, display helper and capture service are separate installation components.

## Steam connectivity

In Amaterasu’s **Multiuser** plugin settings, **Automatic** (default) requests online mode for the first isolated desktop when the console is not playing an online Steam game. An idle, signed-in console does not block online mode. The provider checks the current Steam game process log against live process IDs. Unrecognized clients or uncertain state count as busy. An online reservation lasts until the desktop exits, including reconnects and the grace period. This prevents two simultaneous isolated launches from both going online. It cannot prevent someone opening Steam manually later or detect logins on other machines.

**Always offline** keeps Steam and its games on loopback only. Neither choice changes the console profile or switches a running desktop. End the isolated desktop and start a new one to apply changes. Steam still needs a remembered login and may require interactive sign-in. Qualification checks always stay offline.

## Firewall-limited clients

By default the worker binds ephemeral ports. To reserve one predictable group for a paired client with a stable IP, set `AMATERASU_SEAT_PORT_GROUP=192.0.2.1:49020` on the host service, replacing the example address with the client IP. For that peer only, permit TCP base + 21 (49041) and UDP base + 9 through + 11 (49029–49031) to the host. Other peers keep ephemeral ports. This does not grant pairing or launch access. A busy group fails the launch rather than silently picking blocked ports.

For an online client alongside console Steam, an optional trusted `pasta` executable beside the host binary gives the private Steam bootstrap its own network namespace. It needs `/dev/net/tun`, Bubblewrap user namespaces and an IPv4 resolver. TCP and UDP port forwarding are disabled; outbound DNS uses the host resolver. Without the packaged helper, online mode uses the host network. Offline mode never runs this helper.

## Setup and checks

Build with KWin and Qt 6 development headers, XCB with XTEST, GBM, EGL, GLESv2 and optionally FUSE 3 for gamepads. The private session needs bubblewrap with overlay support, KWin Wayland, Xwayland, PipeWire, WirePlumber and PulseAudio tools. The system needs the host's Virtual Screen driver and a compatible render node.

In Amaterasu, use `bash packaging/linux/deploy-virtual-screen --private-seats` while idle, or pass `--private-seats` to the staged Virtual Screen installer. Use the same service UID for the capture and seat sockets. Set `AMATERASU_SEAT_RENDER_NODE` if the private compositor should use a different GPU. Run `vibeshine-core linux-seat-check` as the service account before enabling the provider. This check uses a disposable home and an offline fixture. It does not start a game. For a service with NoNewPrivileges, set `AMATERASU_SEAT_PAD_SOCKET` to the per-user gamepad service socket when configured.

Set `VIBESHINE_MULTIUSER=1` on the graphical host process and reopen the library. Use `vibeshine-core modules list` to inspect the worker contract. Build the signed feed inputs with the SDK's normal host release builder. A worker update does not change which hosts have Multiuser enabled.

## Tsuki as a Service

For a device without a native Tsuki build, enable **Tsuki as a Service** in the host's Multiuser settings. Set **Tsuki launcher path** to the absolute path of the trusted host executable, without arguments. Enable GameStream and Multiseat in the host copy of Tsuki. Refresh the paired streaming client's app list and open **Tsuki**. The option defaults to off.

Tsuki runs on the console and launches the selected game on a private desktop. It can apply UI plugins and renderers before the host sends the final picture. Input plugins see events after the remote client processes them. Stats overlays cannot measure the remote device's decoder or display. The launcher receives temporary access bound to the active stream and its paired device. It does not need a separate permanent pairing.
