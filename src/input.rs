//! evdev keyboard input: every `/dev/input/event*` that looks like a keyboard is
//! opened non-blocking and polled together, so the built-in keyboard and a USB
//! keyboard both work. Yields raw key events (value: 0 release, 1 press,
//! 2 repeat), each marked with whether it came from the CardputerZero's own
//! keyboard; turning them into characters is the caller's job.
//!
//! Key repeat: a device the kernel repeats for (`EV_REP`, e.g. a USB
//! keyboard) is left to it. The built-in TCA8418 has no `keypad,autorepeat`
//! in its device tree, so the kernel sends no repeats for it; [`Repeater`]
//! makes them in software at [`RepeatRate`]. The kernel's own rate is never
//! changed — that setting is the device's, outliving this process.

use std::fs;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use evdev::{Device, EventType, Key};

/// One key event from a keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub code: u16,
    pub value: i32,
    /// From the built-in TCA8418 keyboard, whose Sym layer sends placeholder
    /// codes that need decoding (see `KeyTranslator`).
    pub builtin: bool,
}

/// Software key repeat: wait `delay` after a press, then repeat every `period`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepeatRate {
    pub delay: Duration,
    pub period: Duration,
}

impl Default for RepeatRate {
    fn default() -> Self {
        RepeatRate { delay: Duration::from_millis(400), period: Duration::from_millis(50) }
    }
}

impl RepeatRate {
    /// `"DELAY,PERIOD"` in milliseconds (`CZ_REPEAT=400,50`); `"0"` = off.
    /// Anything unparsable keeps the default.
    pub fn parse(s: &str) -> Option<RepeatRate> {
        let s = s.trim();
        if s == "0" || s.eq_ignore_ascii_case("off") {
            return None;
        }
        let ms = |v: &str| v.trim().parse::<u64>().ok().filter(|n| *n > 0).map(Duration::from_millis);
        match s.split_once(',') {
            Some((d, p)) => match (ms(d), ms(p)) {
                (Some(delay), Some(period)) => Some(RepeatRate { delay, period }),
                _ => Some(RepeatRate::default()),
            },
            None => Some(RepeatRate::default()),
        }
    }
}

/// Keys that never repeat: modifiers, Caps Lock, and the built-in keyboard's
/// layer keys (Sym KEY_CD, Fn KEY_DVD, and Shift's Sym slot KEY_KPPLUS).
fn repeats(code: u16, builtin: bool) -> bool {
    !matches!(code, 29 | 42 | 54 | 56 | 97 | 100 | 125 | 126 | 58 | 383 | 389) && !(builtin && code == 78)
}

/// The held key on a software-repeated device, and when it repeats next.
#[derive(Debug, Default)]
pub struct Repeater {
    rate: Option<RepeatRate>,
    held: Option<(KeyEvent, Instant)>,
}

impl Repeater {
    pub fn new(rate: Option<RepeatRate>) -> Self {
        Repeater { rate, held: None }
    }

    /// Follow an event from a software-repeated device: a press of a
    /// repeating key starts (or takes over) the repeat, its release ends it.
    /// Modifiers pressed meanwhile leave it running, as a terminal does.
    pub fn observe(&mut self, ev: KeyEvent, now: Instant) {
        let Some(rate) = self.rate else { return };
        match ev.value {
            1 if repeats(ev.code, ev.builtin) => self.held = Some((ev, now + rate.delay)),
            0 if self.held.is_some_and(|(h, _)| h.code == ev.code) => self.held = None,
            _ => {}
        }
    }

    /// When the next repeat is due.
    pub fn deadline(&self) -> Option<Instant> {
        self.held.map(|(_, at)| at)
    }

    /// The repeat due at `now`, if any. The next one is scheduled from `now`,
    /// so a stalled loop never bursts out a backlog.
    pub fn due(&mut self, now: Instant) -> Option<KeyEvent> {
        let rate = self.rate?;
        let (ev, at) = self.held.as_mut()?;
        if now < *at {
            return None;
        }
        *at = now + rate.period;
        Some(KeyEvent { value: 2, ..*ev })
    }

    /// Drop the held key (devices regrabbed, input paused).
    pub fn release_all(&mut self) {
        self.held = None;
    }
}

pub struct Keyboards {
    /// (path, device, built-in, repeated in software)
    devs: Vec<(PathBuf, Device, bool, bool)>,
    repeat: Repeater,
}

/// The built-in keyboard is the one with the Sym and Fn layer keys: its
/// device tree keymap maps them to KEY_CD (383) and KEY_DVD (389), which no
/// ordinary keyboard reports.
fn is_builtin(dev: &Device) -> bool {
    dev.supported_keys().is_some_and(|k| k.contains(Key::KEY_CD) && k.contains(Key::KEY_DVD))
}

fn is_keyboard(dev: &Device) -> bool {
    dev.supported_keys()
        .is_some_and(|k| k.contains(Key::KEY_A) && k.contains(Key::KEY_ENTER))
}

fn set_nonblock(dev: &Device) {
    let fd = dev.as_raw_fd();
    // SAFETY: plain fcntl on an fd we own for the lifetime of `dev`.
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl >= 0 {
            libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
    }
}

impl Keyboards {
    /// Open every keyboard-like event device. `grab` takes them exclusively
    /// (EVIOCGRAB) so the keys do not also reach the console or the launcher.
    /// `repeat` is the software repeat for devices the kernel does not
    /// repeat for (`None` = no software repeat).
    pub fn open(grab: bool, repeat: Option<RepeatRate>) -> io::Result<Self> {
        let mut paths: Vec<PathBuf> = fs::read_dir("/dev/input")?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("event")))
            .collect();
        paths.sort();
        let mut devs = Vec::new();
        for p in paths {
            let Ok(mut dev) = Device::open(&p) else { continue };
            if !is_keyboard(&dev) {
                continue;
            }
            set_nonblock(&dev);
            if grab {
                let _ = dev.grab();
            }
            let builtin = is_builtin(&dev);
            let soft = !dev.supported_events().contains(EventType::REPEAT);
            devs.push((p, dev, builtin, soft));
        }
        if devs.is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no keyboard under /dev/input"));
        }
        Ok(Keyboards { devs, repeat: Repeater::new(repeat) })
    }

    pub fn names(&self) -> Vec<String> {
        self.devs
            .iter()
            .map(|(p, d, b, soft)| {
                let mut tags = Vec::new();
                if *b {
                    tags.push("built-in");
                }
                if *soft {
                    tags.push("soft repeat");
                }
                let tags = if tags.is_empty() { String::new() } else { format!(", {}", tags.join(", ")) };
                format!("{} ({}{tags})", p.display(), d.name().unwrap_or("?"))
            })
            .collect()
    }

    /// Wait up to `timeout_ms` (-1 = forever) for key events on any device.
    /// A device that errors (unplugged) is dropped; an empty set is an error.
    pub fn wait(&mut self, timeout_ms: i32) -> io::Result<Vec<KeyEvent>> {
        let mut pfds: Vec<libc::pollfd> = self
            .devs
            .iter()
            .map(|(_, d, _, _)| libc::pollfd { fd: d.as_raw_fd(), events: libc::POLLIN, revents: 0 })
            .collect();
        // Wake for a due repeat even when no key moves.
        let timeout_ms = match self.repeat.deadline() {
            Some(at) => {
                let left = at.saturating_duration_since(Instant::now()).as_millis().min(i32::MAX as u128) as i32;
                if timeout_ms < 0 { left } else { timeout_ms.min(left) }
            }
            None => timeout_ms,
        };
        // SAFETY: pfds is a valid, correctly sized pollfd array.
        let r = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if r < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted { Ok(Vec::new()) } else { Err(e) };
        }
        let mut out = Vec::new();
        let mut dead = Vec::new();
        for (i, pfd) in pfds.iter().enumerate() {
            if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                dead.push(i);
                continue;
            }
            if pfd.revents & libc::POLLIN == 0 {
                continue;
            }
            let (builtin, soft) = (self.devs[i].2, self.devs[i].3);
            match self.devs[i].1.fetch_events() {
                Ok(it) => {
                    let now = Instant::now();
                    for e in it.filter(|e| e.event_type() == EventType::KEY) {
                        let ev = KeyEvent { code: e.code(), value: e.value(), builtin };
                        if soft {
                            self.repeat.observe(ev, now);
                        }
                        out.push(ev);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => dead.push(i),
            }
        }
        if !dead.is_empty() {
            self.repeat.release_all();
        }
        for i in dead.into_iter().rev() {
            self.devs.remove(i);
        }
        if let Some(ev) = self.repeat.due(Instant::now()) {
            out.push(ev);
        }
        if self.devs.is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "all keyboards gone"));
        }
        Ok(out)
    }

    /// Release exclusive grabs (before handing the keyboard to a child).
    pub fn ungrab(&mut self) {
        self.repeat.release_all();
        for (_, d, _, _) in &mut self.devs {
            let _ = d.ungrab();
        }
    }

    pub fn regrab(&mut self) {
        for (_, d, _, _) in &mut self.devs {
            let _ = d.grab();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(code: u16, value: i32) -> KeyEvent {
        KeyEvent { code, value, builtin: true }
    }

    #[test]
    fn a_held_key_repeats_after_the_delay_at_the_period() {
        let rate = RepeatRate { delay: Duration::from_millis(400), period: Duration::from_millis(50) };
        let mut r = Repeater::new(Some(rate));
        let t0 = Instant::now();
        r.observe(ev(31, 1), t0); // S down
        assert_eq!(r.due(t0 + Duration::from_millis(399)), None, "not before the delay");
        assert_eq!(r.due(t0 + Duration::from_millis(400)), Some(ev(31, 2)));
        assert_eq!(r.due(t0 + Duration::from_millis(420)), None, "then at the period");
        assert_eq!(r.due(t0 + Duration::from_millis(450)), Some(ev(31, 2)));
        // A stalled loop gets one repeat, not a backlog.
        assert_eq!(r.due(t0 + Duration::from_secs(5)), Some(ev(31, 2)));
        assert_eq!(r.due(t0 + Duration::from_secs(5)), None);
        r.observe(ev(31, 0), t0 + Duration::from_secs(6));
        assert_eq!(r.deadline(), None, "release stops it");
    }

    #[test]
    fn modifiers_and_layer_keys_do_not_repeat_or_interrupt() {
        let mut r = Repeater::new(Some(RepeatRate::default()));
        let t0 = Instant::now();
        for code in [42, 29, 383, 389, 78] {
            r.observe(ev(code, 1), t0);
            assert_eq!(r.deadline(), None, "{code} does not repeat");
        }
        r.observe(ev(17, 1), t0); // W
        r.observe(ev(42, 1), t0); // Shift pressed meanwhile
        r.observe(ev(42, 0), t0);
        assert!(r.deadline().is_some(), "W keeps repeating");
        r.observe(ev(30, 1), t0); // A takes over
        r.observe(ev(17, 0), t0); // releasing W does not stop A
        assert!(r.due(t0 + Duration::from_secs(1)).is_some_and(|e| e.code == 30));
    }

    #[test]
    fn the_rate_parses_from_the_environment_form() {
        assert_eq!(RepeatRate::parse("300,30"), Some(RepeatRate { delay: Duration::from_millis(300), period: Duration::from_millis(30) }));
        assert_eq!(RepeatRate::parse("0"), None);
        assert_eq!(RepeatRate::parse("off"), None);
        assert_eq!(RepeatRate::parse("junk"), Some(RepeatRate::default()));
        let mut off = Repeater::new(None);
        off.observe(ev(31, 1), Instant::now());
        assert_eq!(off.deadline(), None);
    }
}
