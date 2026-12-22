//! Lifecycle of the host's managed screen slots. Plugins can model an
//! admissible selection without acquiring, releasing or retaining a lease.
pub const MAX_SCREENS: u8 = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Slot {
    #[default]
    Empty,
    Starting,
    Streaming,
    Retained,
    Stopping,
}

impl Slot {
    /// A game and a monitor may hold separate references to one display.
    /// Either live connection makes the display a streaming screen.
    pub fn shared(self, other: Self) -> Self {
        use Slot::*;
        match (self, other) {
            (Streaming, _) | (_, Streaming) => Streaming,
            (Starting, _) | (_, Starting) => Starting,
            (Retained, _) | (_, Retained) => Retained,
            (Stopping, _) | (_, Stopping) => Stopping,
            _ => Empty,
        }
    }
}

/// Summarize distinct screen leases, rather than counting video connections.
/// A device may be streaming one monitor while another waits for Resume.
#[derive(Default)]
pub struct ScreenUsage {
    pub starting: usize,
    pub streaming: usize,
    pub retained: usize,
    pub stopping: usize,
}

impl ScreenUsage {
    pub fn observe(&mut self, slot: Slot) {
        match slot {
            Slot::Starting => self.starting += 1,
            Slot::Streaming => self.streaming += 1,
            Slot::Retained => self.retained += 1,
            Slot::Stopping => self.stopping += 1,
            Slot::Empty => {}
        }
    }

    /// A retained output is still
    /// ready for its owner even though its transport has stopped.
    pub fn lifecycle(&self) -> &'static str {
        if self.streaming + self.retained > 0 {
            "ready"
        } else if self.starting > 0 {
            "applying"
        } else if self.stopping > 0 {
            "leased"
        } else {
            "released"
        }
    }
}

/// A reconnect reuses its output even when the operator lowered the limit.
/// Never allocate a duplicate while an earlier attempt is still settling.
pub fn select_slot(slots: &[Slot; MAX_SCREENS as usize], create: bool) -> Option<u8> {
    let find = |slot| slots.iter().position(|s| *s == slot).map(|i| i as u8);
    if let Some(retained) = find(Slot::Retained) {
        return Some(retained);
    }
    if !create
        || slots
            .iter()
            .any(|s| matches!(s, Slot::Starting | Slot::Stopping))
    {
        return None;
    }
    find(Slot::Empty)
}
