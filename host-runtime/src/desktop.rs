//! Optional local operator provider. The trusted host resolves typed commands,
//! validates pending tickets and owns the native loop for one listener lifetime.
mod provider;
use super::{Application, Pairing};
pub use provider::bundled;
use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use streaming_desktop::{
    Id, Notification, Notifications, Response,
    tray::{Event, Menu, MenuItem, Tray, TrayConfig, TrayHandle},
};
pub use streaming_desktop::{TextInput, tray::Icon};
use streaming_host_core::CoreUpdates;
pub use streaming_host_core::SessionStatus;

#[derive(Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub name: &'static str,
    pub supervised: bool,
    pub session: SessionStatus,
    pub request: Option<(u64, IpAddr)>,
    pub updates: usize,
    pub muted: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Command {
    Open = 1,
    Pair,
    Library,
    Check,
    Mute,
    Restart,
    Quit,
    Hide,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Home,
    Updates,
    Pair(u64),
}

pub struct Notice {
    pub title: String,
    pub body: String,
    pub button: &'static str,
    pub page: Page,
    pub input: Option<TextInput<'static>>,
}

pub struct View {
    pub title: String,
    pub icon: Icon,
    pub menu: Vec<(Command, String)>,
    pub notices: Vec<Notice>,
}

/// A trusted linked provider, called with current and previous observations.
/// Select once before running the host; `None` leaves desktop support absent.
pub type Provider = fn(&Snapshot, Option<&Snapshot>) -> View;
static PROVIDER: OnceLock<Option<Provider>> = OnceLock::new();
pub fn select(provider: Option<Provider>) -> Result<(), &'static str> {
    PROVIDER
        .set(provider)
        .map_err(|_| "desktop provider already selected")
}

pub(super) struct Host<'a> {
    pub app: &'a Application,
    pub console: SocketAddr,
    pub pairing: &'a Pairing,
    pub updates: &'a CoreUpdates,
    pub stopping: &'a AtomicBool,
    pub supervised: bool,
}

impl Host<'_> {
    fn snapshot(&self, muted: bool) -> Snapshot {
        Snapshot {
            name: self.app.name,
            supervised: self.supervised,
            session: self.pairing.session_status(),
            request: self.pairing.pending().last().map(|p| (p.ticket, p.peer)),
            updates: self.updates.notices().0,
            muted,
        }
    }

    fn open(&self, route: &str) {
        if streaming_desktop::open_local_page(self.console, route).is_err() {
            eprintln!(
                "Could not open the browser. Visit https://{}/",
                self.console
            );
        }
    }

    fn enabled(&self) -> bool {
        #[cfg(target_os = "linux")]
        if rustix::process::geteuid().is_root()
            || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none_or(|bus| bus.is_empty())
        {
            return false;
        }
        #[cfg(windows)]
        if !streaming_desktop::has_user_session() {
            return false;
        }
        self.console.ip().is_loopback() && self.pairing.system_tray_enabled()
    }
}

fn route(page: Page, response: Response, pending: Option<u64>) -> Option<String> {
    use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
    match (page, response) {
        (_, Response::Closed | Response::Action(1..)) => None,
        (Page::Pair(ticket), response) if pending == Some(ticket) => {
            // A non-secret draft only, never approval. Keep the name out of HTTP
            // requests and don't forward a PIN accidentally typed here.
            let mut path = format!("/pair#ticket={ticket}");
            if let Response::Reply(value) = response {
                let name = value.trim();
                if !name.is_empty()
                    && name.len() <= 96
                    && !name.chars().any(char::is_control)
                    && !name.chars().all(|c| c.is_ascii_digit())
                {
                    path.push_str("&name=");
                    path.push_str(&utf8_percent_encode(name, NON_ALPHANUMERIC).to_string());
                }
            }
            Some(path)
        }
        (Page::Pair(_), _) | (_, Response::Reply(_)) => None,
        (Page::Home, _) => Some("/".into()),
        (Page::Updates, _) => Some("/plugins".into()),
    }
}

#[derive(Default)]
struct Alerts {
    center: Option<Notifications>,
    live: Vec<(Id, Page, Instant)>,
    retry: Option<Instant>,
}

impl Alerts {
    fn show(&mut self, app: &Application, notice: Notice) {
        if self.retry.is_some_and(|retry| Instant::now() < retry) {
            return;
        }
        let result = (|| {
            if self.center.is_none() {
                self.center = Some(Notifications::open(
                    &format!("Streaming.{}", app.id),
                    app.name,
                )?);
            }
            let center = self.center.as_mut().unwrap();
            let id = center.show(Notification {
                title: &notice.title,
                body: &notice.body,
                actions: &[notice.button],
                input: notice.input,
            })?;
            self.live.push((id, notice.page, Instant::now()));
            Ok::<_, streaming_desktop::Error>(())
        })();
        if result.is_err() {
            eprintln!("Desktop notifications unavailable; use the tray or web console.");
            *self = Self {
                retry: Some(Instant::now() + Duration::from_secs(30)),
                ..Self::default()
            };
        }
    }

    fn poll(&mut self, host: &Host, pending: Option<u64>) {
        let Some(center) = &mut self.center else {
            return;
        };
        self.live.retain(|&(id, page, at)| {
            if at.elapsed() >= Duration::from_secs(120)
                || matches!(page, Page::Pair(ticket) if pending != Some(ticket))
            {
                center.close(id);
                return false;
            }
            true
        });
        while let Some((id, response)) = center.poll() {
            let Some(i) = self.live.iter().position(|entry| entry.0 == id) else {
                continue;
            };
            let (_, page, _) = self.live.swap_remove(i);
            let current = host.pairing.pending().last().map(|r| r.ticket);
            if let Some(path) = route(page, response, current) {
                host.open(&path);
            }
        }
    }
}

const CONFIRM: u32 = 100;
const CONFIRM_FOR: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Controls {
    muted: bool,
    confirm: Option<(Command, Instant)>,
}

impl Controls {
    fn menu(&self, view: &View, supervised: bool) -> Menu {
        let mut menu = Menu::new()
            .item(MenuItem::button(99, &view.title).enabled(false))
            .item(MenuItem::separator());
        for (command, label) in &view.menu {
            if *command == Command::Quit && supervised {
                continue;
            }
            menu = menu.item(MenuItem::button(*command as u32, label));
        }
        if let Some((command, _)) = self.confirm {
            let label = if command == Command::Quit {
                "Confirm quit and end streams"
            } else {
                "Confirm restart and end streams"
            };
            menu = menu
                .item(MenuItem::separator())
                .item(MenuItem::button(CONFIRM, label));
        }
        menu
    }

    fn command(&mut self, view: &View, event: Event, supervised: bool) -> Option<Command> {
        let command = match event {
            Event::LeftClick if view.menu.iter().any(|(c, _)| *c == Command::Open) => Command::Open,
            Event::Menu(id) if id.0 == CONFIRM => {
                let (command, at) = self.confirm.take()?;
                if at.elapsed() >= CONFIRM_FOR || (supervised && command == Command::Quit) {
                    return None;
                }
                return view
                    .menu
                    .iter()
                    .any(|item| item.0 == command)
                    .then_some(command);
            }
            Event::Menu(id) => view.menu.iter().find(|item| item.0 as u32 == id.0)?.0,
            _ => return None,
        };
        self.confirm = None;
        match command {
            Command::Quit if supervised => None,
            Command::Restart | Command::Quit => {
                self.confirm = Some((command, Instant::now()));
                None
            }
            Command::Mute => {
                self.muted = !self.muted;
                Some(command)
            }
            _ => Some(command),
        }
    }
}

// Return true only if we consumed the service wake-up or a confirmed lifecycle
// command. An unavailable desktop, hidden icon or failed provider falls back to
// the regular headless wait, never a restart.
impl Host<'_> {
    pub(super) fn run(
        &self,
        wait: &mut mpsc::Receiver<()>,
        maintain: &mut (impl FnMut() + Send),
        activate: &(impl Fn() -> bool + Sync),
    ) -> bool {
        let Some(provider) = *PROVIDER.get_or_init(|| Some(bundled)) else {
            return false;
        };
        if !self.enabled() {
            return false;
        }
        let initial = self.snapshot(false);
        let view = provider(&initial, None);
        let controls = Controls::default();
        let config = TrayConfig::new(view.icon.clone())
            .tooltip(&view.title)
            .menu(controls.menu(&view, self.supervised));
        let Ok(tray) = Tray::new(config) else {
            eprintln!("Desktop tray unavailable; continuing without it.");
            return false;
        };
        let (send, events) = mpsc::sync_channel(16);
        let handle = tray.handle();
        std::thread::scope(|scope| {
            let worker = std::thread::Builder::new()
                .name("host-desktop".into())
                .spawn_scoped(scope, move || {
                    // Also ask the main thread to leave AppKit/Win32 on unwind.
                    struct Cleanup(TrayHandle);
                    impl Drop for Cleanup {
                        fn drop(&mut self) {
                            let _ = self.0.quit();
                        }
                    }
                    let tray = Cleanup(handle);
                    let mut controls = controls;
                    let mut current = initial;
                    let mut view = view;
                    let mut alerts = Alerts::default();
                    let mut observed = Instant::now();
                    let mut tick = Instant::now();
                    loop {
                        if self.stopping.load(Ordering::Acquire) {
                            return true;
                        }
                        if tick.elapsed() >= Duration::from_secs(60) {
                            maintain();
                            tick = Instant::now();
                        }
                        if observed.elapsed() >= Duration::from_secs(1)
                            || current.muted != controls.muted
                        {
                            if activate() {
                                return true;
                            }
                            let next = self.snapshot(controls.muted);
                            if current != next {
                                view = provider(&next, Some(&current));
                                current = next;
                                let _ = tray.0.set_tooltip(&view.title);
                                let _ = tray.0.set_icon(view.icon.clone());
                                let _ = tray.0.set_menu(controls.menu(&view, self.supervised));
                            }
                            observed = Instant::now();
                        }
                        if !controls.muted {
                            if self.pairing.take_security_notice() {
                                alerts.show(self.app,Notice{title:"Host security activity".into(),body:"A remote sign-in, owner change or sign-in limit was recorded. Review Security in Maintenance.".into(),button:"Open console",page:Page::Home,input:None});
                            }
                            for notice in view.notices.drain(..) {
                                alerts.show(self.app, notice);
                            }
                            alerts.poll(self, current.request.map(|p| p.0));
                        } else {
                            view.notices.clear();
                        }
                        let last = controls.confirm;
                        if last.is_some_and(|(_, at)| at.elapsed() >= CONFIRM_FOR) {
                            controls.confirm = None;
                        }
                        match events.try_recv() {
                            Err(mpsc::TryRecvError::Disconnected) => return false,
                            Err(mpsc::TryRecvError::Empty) => (),
                            Ok(event) => match controls.command(&view, event, self.supervised) {
                                Some(Command::Open) => self.open("/"),
                                Some(Command::Pair) => self.open("/pair"),
                                Some(Command::Library) => self.open("/library"),
                                Some(Command::Check) => {
                                    self.updates.check();
                                    self.open("/plugins");
                                }
                                Some(Command::Mute) => alerts = Alerts::default(),
                                Some(Command::Restart) => return true,
                                Some(Command::Quit) => {
                                    self.stopping.store(true, Ordering::Release);
                                    return true;
                                }
                                Some(Command::Hide) => return false,
                                None => (),
                            },
                        }
                        if controls.confirm != last {
                            let _ = tray.0.set_menu(controls.menu(&view, self.supervised));
                        }
                        match wait.recv_timeout(Duration::from_millis(200)) {
                            Ok(()) => return true,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
                            Err(mpsc::RecvTimeoutError::Timeout) => (),
                        }
                    }
                });
            let Ok(worker) = worker else { return false };
            // On macOS this must remain on the process main thread.
            if tray
                .run(move |event| {
                    let _ = send.try_send(event);
                })
                .is_err()
            {
                eprintln!("Desktop tray closed; the host can continue without it.");
            }
            worker.join().unwrap_or(false)
        })
    }
}

#[cfg(test)]
mod tests;
