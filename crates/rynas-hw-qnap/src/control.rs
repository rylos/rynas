//! LEDs, buttons and the alarm. Everything here works on a [`Confirmed`] machine: the only way
//! to build one is [`confirm`], which needs the model table's signature and the chip named by
//! its own driver. The worker polls the buttons (gpio-f7188x has no interrupts: 4 Hz at rest,
//! 8 Hz while a button moves) and software-blinks the LEDs; with no button worth reading,
//! nothing blinking, no retry and no alarm due it sleeps until something changes
//! ([`Controller::tick`]). A line is only touched if it is in the direction the model says
//! (output for an LED, input for a button), and rynas never changes a direction.
//!
//! LED writes need `led_control` **and**, on a model not verified on hardware, the user's own
//! confirmation of the mapping ([`Controller::confirm_mapping`]).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rynas_api_types::storage::HealthVerdict;

use crate::api::{BayLed, BeepKind, ButtonAction, ButtonEvent, Feature, QnapSettings, QnapStatus, StatusLed, UsbLed};
use crate::beep::{self, Speaker};
use crate::disks::BayState;
use crate::gpio::{Direction, Gpio};
use crate::model::{self, Chip, Line, Model};

/// Button poll and the vendor's blink step (the status and USB LEDs toggle every 125 ms),
/// while something moves ([`Controller::tick`])...
const POLL: Duration = Duration::from_millis(125);
/// ...and the button poll on a quiet box (no blink, no press): 4 wake-ups a second instead
/// of 8 (a Bay Trail box with a freeze history). A level change is confirmed by a second read
/// [`CONFIRM`] later, so a tap counts when one poll falls inside it: a 150 ms tap is caught
/// 60 % of the time (100 % from 250 ms on); at 8 Hz with two polls needed it was 20 %.
/// gpio-f7188x has no interrupts: no edge events to wait on.
const IDLE_POLL: Duration = Duration::from_millis(250);
/// Second read of a button level that just changed (debounce without waiting a whole poll).
const CONFIRM: Duration = Duration::from_millis(30);
/// Ticks per slow toggle (the vendor's alternate green/red: every 500 ms).
const SLOW_TICKS: u64 = 4;
/// The first attempt again at writes that failed; each attempt that fails again doubles the
/// wait up to [`RETRY_MAX`], so that a line that always fails does not keep the worker awake.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// Button polls a level must hold to count (debounce).
const STABLE: u8 = 2;
/// A sounding alarm repeats after this long.
const ALARM_REPEAT: Duration = Duration::from_secs(300);
/// At most one notification per button in this time: a line that bounces must not flood.
const NOTIFY_MIN: Duration = Duration::from_secs(60);
const MAX_EVENTS: usize = 20;
/// The GPIO banks' chip label.
const CHIP_PREFIX: &str = "gpio-f7188x-";
/// Below rynasd's state directory: the model the user confirmed the mapping of.
const CONFIRM_FILE: &str = "qnap-mapping-confirmed";
/// Below rynasd's state directory: the disks whose alarm was muted ([`mute_key`] per line;
/// older versions wrote `bay:device`, taken over by [`Controller::set_bays`]).
const MUTE_FILE: &str = "qnap-alarm-muted";

fn chip_label(l: Line) -> String {
    format!("{CHIP_PREFIX}{}", l.bank)
}

/// Proof that this machine is the model and its chip was confirmed; only [`confirm`] makes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Confirmed {
    model: &'static Model,
    gpio_loaded: bool,
}

impl Confirmed {
    pub fn model(&self) -> &'static Model {
        self.model
    }

    /// `gpio-f7188x` is loaded, with the banks of the model's chip.
    pub fn gpio_loaded(&self) -> bool {
        self.gpio_loaded
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmError {
    /// The hwmon driver is not loaded, so the chip is unknown.
    ChipUnknown,
    /// The driver names another chip, or a fan turns on a fanless model.
    ChipMismatch,
    /// gpio-f7188x is loaded but its banks have another layout.
    BanksMismatch,
    /// The GPIO chips cannot be listed: nothing can be said about them.
    GpioUnreadable,
}

/// The chip check on an identified model. An empty chip list means the GPIO driver is not
/// loaded (the machine is still confirmed, the lines are unavailable); a list that cannot be
/// read confirms nothing.
pub fn confirm(root: &Path, m: &'static Model, gpio: &mut dyn Gpio) -> Result<Confirmed, ConfirmError> {
    match model::chip(root, m) {
        Chip::Confirmed => {}
        Chip::Unknown => return Err(ConfirmError::ChipUnknown),
        Chip::Mismatch => return Err(ConfirmError::ChipMismatch),
    }
    let banks = banks(gpio).map_err(|_| ConfirmError::GpioUnreadable)?;
    if !banks.is_empty() && banks != m.gpio_banks {
        return Err(ConfirmError::BanksMismatch);
    }
    Ok(Confirmed { model: m, gpio_loaded: !banks.is_empty() })
}

/// The lines of each `gpio-f7188x-<n>` chip, by `n`; empty when none exists.
fn banks(gpio: &mut dyn Gpio) -> Result<Vec<u32>, String> {
    let mut banks: Vec<(u32, u32)> = gpio
        .chips()?
        .iter()
        .filter_map(|c| Some((c.label.strip_prefix(CHIP_PREFIX)?.parse().ok()?, c.lines)))
        .collect();
    banks.sort();
    Ok(banks.into_iter().map(|(_, n)| n).collect())
}

/// A logical state as the electrical level of the line.
pub(crate) fn level(l: Line, on: bool) -> bool {
    on != l.active_low
}

/// The GPIO chip of a line.
pub(crate) fn label_of(l: Line) -> String {
    chip_label(l)
}

/// What the confirmation file holds: the model and this machine's MAC addresses, so that a
/// confirmation does not follow the disks to another machine. `None` when one is unreadable.
fn confirmation_text(root: &Path, m: &Model) -> Option<String> {
    let macs: Option<Vec<String>> = m.nics.iter().map(|n| model::nic_mac(root, n).map(|a| a.to_ascii_lowercase())).collect();
    Some(format!("{}\n{}\n", m.id, macs?.join(" ")))
}

/// The user confirmed the mapping on this machine (always true on a verified model).
pub fn mapping_confirmed_on(root: &Path, state_dir: &Path, m: &Model) -> bool {
    m.verified
        || (confirmation_text(root, m).is_some()
            && std::fs::read_to_string(state_dir.join(CONFIRM_FILE)).ok() == confirmation_text(root, m))
}

/// Stores the confirmation for this machine (the tests of the Super I/O worker).
#[cfg(test)]
pub fn write_confirmation(root: &Path, state_dir: &Path, m: &Model) -> Result<(), String> {
    let text = confirmation_text(root, m).ok_or("the machine's MAC addresses cannot be read")?;
    std::fs::write(state_dir.join(CONFIRM_FILE), text).map_err(|e| format!("{CONFIRM_FILE}: {e}"))
}

/// What the LEDs should show.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outputs {
    pub status_green: bool,
    pub status_red: bool,
    pub bays: Vec<bool>,
    pub usb: bool,
    /// Raw levels of the four brightness lines.
    pub brightness: [bool; 4],
    /// The word for the status document.
    pub status_word: &'static str,
    /// Which LEDs blink, whether the case has them or not: the controller counts only the
    /// lines it drives ([`Controller::tick`]'s pace).
    pub status_blinks: bool,
    pub bay_blinks: Vec<bool>,
    pub usb_blinks: bool,
    pub any_blink: bool,
}

/// The vendor's brightness (`sio_sys_set_led_in_night_mode`): 100 % all four lines high, 50 %
/// lines 1 and 3 high, 0 % all low.
pub fn brightness_levels(percent: u8) -> [bool; 4] {
    match percent {
        0 => [false; 4],
        50 => [false, true, false, true],
        _ => [true; 4],
    }
}

/// Disk state of a bay as its LED: `(on, blinks)`. Failed: steady, warning: blinks.
pub fn bay_led(state: &BayState) -> (bool, bool) {
    match state.health {
        HealthVerdict::Failing => (true, false),
        HealthVerdict::Warning => (true, true),
        HealthVerdict::Healthy | HealthVerdict::Unknown => (false, false),
    }
}

/// The LEDs for these settings and disks at the blink phases (`fast`: 125 ms, `slow`: 500 ms).
pub fn outputs(s: &QnapSettings, bays: &[BayState], fast: bool, slow: bool) -> Outputs {
    let failing = bays.iter().any(|b| b.health == HealthVerdict::Failing);
    let warning = bays.iter().any(|b| b.health == HealthVerdict::Warning);
    let mode = match s.status_led {
        StatusLed::Auto if failing => StatusLed::Red,
        StatusLed::Auto if warning => StatusLed::RedBlink,
        StatusLed::Auto => StatusLed::Green,
        m => m,
    };
    let (status_green, status_red, status_word, status_blinks) = match mode {
        StatusLed::Auto | StatusLed::Green => (true, false, "green", false),
        StatusLed::GreenBlink => (fast, false, "green-blink", true),
        StatusLed::Red => (false, true, "red", false),
        StatusLed::RedBlink => (false, fast, "red-blink", true),
        StatusLed::Alternate => (slow, !slow, "alternate", true),
        StatusLed::Off => (false, false, "off", false),
    };
    let mut bay_blinks = Vec::with_capacity(bays.len());
    let disks = bays
        .iter()
        .map(|b| {
            let (on, blinks) = if s.disk_leds { bay_led(b) } else { (false, false) };
            bay_blinks.push(on && blinks);
            on && (!blinks || slow)
        })
        .collect();
    let usb_blinks = s.usb_led == UsbLed::Blink;
    let usb = match s.usb_led {
        UsbLed::Off => false,
        UsbLed::On => true,
        UsbLed::Blink => fast,
    };
    let any_blink = status_blinks || usb_blinks || bay_blinks.iter().any(|b| *b);
    Outputs {
        status_green,
        status_red,
        bays: disks,
        usb,
        brightness: brightness_levels(s.led_brightness),
        status_word,
        status_blinks,
        bay_blinks,
        usb_blinks,
        any_blink,
    }
}

#[derive(Debug, Default)]
struct Button {
    /// The pressed level seen for [`STABLE`] polls, once known.
    pressed: Option<bool>,
    seen: Option<bool>,
    count: u8,
    since: Option<Instant>,
    last_notified: Option<Instant>,
}

/// The button is held, or its level changed and is not stable yet: polled fast until it
/// settles (a press is caught at the idle pace, measured at the fast one).
fn button_moving(b: &Button) -> bool {
    b.pressed == Some(true) || button_moving_level(b)
}

/// The level read last differs from the stable one (a change not confirmed yet).
fn button_moving_level(b: &Button) -> bool {
    b.seen.is_some() && b.seen != b.pressed
}

fn button(g: &mut Inner, reset: bool) -> &mut Button {
    if reset { &mut g.reset } else { &mut g.usb_copy }
}

/// Whether the button on `line` is pressed now (its active level); `None` when the read fails.
fn read_button(g: &mut Inner, line: Line) -> Option<bool> {
    match g.gpio.read(&chip_label(line), line.offset) {
        Ok(high) => Some(high != line.active_low),
        Err(e) => {
            tracing::debug!("qnap: button read: {e}");
            None
        }
    }
}

/// What a button's first read of a tick found ([`Controller::tick`]).
enum FirstRead {
    /// A press was released after this many ms.
    Held(u32),
    /// The level just changed: read again [`CONFIRM`] later.
    Confirm,
    Nothing,
}

/// A press has been released: how long it was held. The state of the button decides: a button
/// found held at start is ignored until it is released.
fn poll_button(b: &mut Button, raw_pressed: bool, now: Instant) -> Option<u32> {
    if b.seen == Some(raw_pressed) {
        b.count = b.count.saturating_add(1);
    } else {
        b.seen = Some(raw_pressed);
        b.count = 1;
    }
    if b.count < STABLE {
        return None;
    }
    match b.pressed {
        None => {
            b.pressed = Some(raw_pressed);
            None
        }
        Some(p) if p == raw_pressed => None,
        Some(_) => {
            b.pressed = Some(raw_pressed);
            if raw_pressed {
                b.since = Some(now);
                None
            } else {
                b.since.take().map(|t| now.duration_since(t).as_millis().min(u32::MAX as u128) as u32)
            }
        }
    }
}

struct Inner {
    gpio: Box<dyn Gpio>,
    settings: QnapSettings,
    mapping_ok: bool,
    bays: Vec<BayState>,
    fast: bool,
    slow: bool,
    /// Levels the hardware really has, line by line (a failed write leaves it out, so it is
    /// tried again).
    written: HashMap<Line, bool>,
    write_failed: bool,
    /// When failed writes are tried again, and the wait that led there (doubled at each
    /// attempt that fails again).
    retry_at: Option<Instant>,
    retry_wait: Duration,
    /// An LED rynas drives is blinking.
    any_blink: bool,
    led_lines: Vec<Line>,
    reset: Button,
    usb_copy: Button,
    events: VecDeque<ButtonEvent>,
    alarm: bool,
    alarm_at: Option<Instant>,
    /// [`mute_key`] of the failures the user muted; survives a restart.
    muted: HashSet<String>,
    wrong_direction: Vec<Line>,
}

impl Inner {
    fn driving(&self, gpio_loaded: bool) -> bool {
        self.settings.led_control && self.mapping_ok && gpio_loaded
    }
}

/// `bay:serial` of a disk: the serial stays with the drive, while kernel names follow the probe
/// order and a reboot can swap them between the bays. `bay:device` while the storage check has
/// not named the disk (or the drive reports no serial).
fn mute_key(b: &BayState) -> String {
    format!("{}:{}", b.bay, if b.serial.is_empty() { &b.device } else { &b.serial })
}

/// Whether the failure of the disk in `b` was muted. Until the storage check names the disk
/// (its first run comes a minute after rynasd starts, while md's failed members are known at
/// once) a mute of its bay holds: silence for that minute, never a muted disk sounding again.
fn is_muted(muted: &HashSet<String>, b: &BayState) -> bool {
    if b.serial.is_empty() {
        let bay = format!("{}:", b.bay);
        muted.iter().any(|k| k.starts_with(&bay))
    } else {
        muted.contains(&mute_key(b))
    }
}

/// One hardware controller per confirmed machine.
pub struct Controller {
    confirmed: Confirmed,
    speaker: Arc<dyn Speaker>,
    notify: Box<dyn Fn(&ButtonEvent) + Send + Sync>,
    state_dir: Option<PathBuf>,
    /// What a confirmation on this machine stores (read once, at start).
    confirmation: Option<String>,
    inner: Mutex<Inner>,
    tick_no: AtomicU64,
    beeping: Arc<AtomicBool>,
    beep_stop: Arc<AtomicBool>,
    /// rynasd is stopping ([`Controller::shutdown`]): no tone starts any more.
    stopped: AtomicBool,
    /// Set by [`Controller::kick`]: the worker's wait ends early.
    wake: Mutex<bool>,
    wake_cv: Condvar,
    /// A Super I/O worker is running: no GPIO access at all.
    paused: AtomicBool,
    /// One worker at a time.
    worker_gate: Mutex<()>,
    /// `flock` held while polling, so that a worker cannot run behind rynasd's back.
    lock_path: Option<PathBuf>,
    lock: Mutex<Option<std::fs::File>>,
}

fn flock(path: &Path) -> Result<std::fs::File, String> {
    use std::os::fd::AsRawFd;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let f = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // SAFETY: flock on a descriptor this function owns; it blocks while a worker holds it
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!("{}: {}", path.display(), std::io::Error::last_os_error()));
    }
    Ok(f)
}

impl Controller {
    /// `root`: the tree the machine was identified in. `state_dir`: where the mapping
    /// confirmation and the muted alarms are kept (`None` in tests that do not need them).
    /// `lock_path`: taken while polling (`None`: nothing else can use the chip). The speaker
    /// is silenced first: a previous process may have died in the middle of a tone.
    pub fn new(
        confirmed: Confirmed,
        root: &Path,
        mut gpio: Box<dyn Gpio>,
        speaker: Arc<dyn Speaker>,
        notify: Box<dyn Fn(&ButtonEvent) + Send + Sync>,
        state_dir: Option<PathBuf>,
        lock_path: Option<PathBuf>,
    ) -> Self {
        speaker.stop();
        let lock = lock_path.as_deref().and_then(|p| match flock(p) {
            Ok(f) => Some(f),
            Err(e) => {
                tracing::warn!("qnap: {e}");
                None
            }
        });
        let m = confirmed.model();
        // the disks are in their bays from the start, and a RAID member md marked failed
        // (/proc/mdstat) is failing from the start too; the other verdicts come with rynasd's
        // first storage check (a minute after it starts, none while the inventory fails)
        let bays = crate::disks::bay_states(root, m, &[]);
        let mut wrong_direction = Vec::new();
        let mut led_lines = Vec::new();
        if confirmed.gpio_loaded() {
            // only the LEDs the case has: a missing one's line is never written
            let mut leds = vec![m.status_green, m.status_red];
            if m.usb_led_fitted {
                leds.push(m.usb_led);
            }
            leds.extend(m.brightness);
            if m.disk_leds_fitted {
                leds.extend(m.bays.iter().map(|b| b.err_led));
            }
            for l in leds {
                if gpio.direction(&chip_label(l), l.offset) == Ok(Direction::Output) {
                    led_lines.push(l);
                } else {
                    wrong_direction.push(l);
                }
            }
            let buttons: &[Line] = if m.usb_copy_button_fitted { &[m.reset_button, m.usb_copy_button] } else { &[m.reset_button] };
            for &l in buttons {
                if gpio.direction(&chip_label(l), l.offset) != Ok(Direction::Input) {
                    wrong_direction.push(l);
                }
            }
        }
        let read_state = |file: &str| state_dir.as_ref().and_then(|d| std::fs::read_to_string(d.join(file)).ok());
        let mapping_ok = m.verified || state_dir.as_ref().is_some_and(|d| mapping_confirmed_on(root, d, m));
        let muted = read_state(MUTE_FILE)
            .map(|t| t.lines().map(str::to_string).collect())
            .unwrap_or_default();
        Self {
            confirmed,
            speaker,
            notify,
            state_dir,
            confirmation: confirmation_text(root, m),
            inner: Mutex::new(Inner {
                gpio,
                settings: QnapSettings::default(),
                mapping_ok,
                bays,
                fast: false,
                slow: false,
                written: HashMap::new(),
                write_failed: false,
                retry_at: None,
                retry_wait: Duration::ZERO,
                any_blink: false,
                led_lines,
                reset: Button::default(),
                usb_copy: Button::default(),
                events: VecDeque::new(),
                alarm: false,
                alarm_at: None,
                muted,
                wrong_direction,
            }),
            tick_no: AtomicU64::new(0),
            beeping: Arc::new(AtomicBool::new(false)),
            beep_stop: Arc::new(AtomicBool::new(false)),
            stopped: AtomicBool::new(false),
            wake: Mutex::new(false),
            wake_cv: Condvar::new(),
            paused: AtomicBool::new(false),
            worker_gate: Mutex::new(()),
            lock_path,
            lock: Mutex::new(lock),
        }
    }

    pub fn model(&self) -> &'static Model {
        self.confirmed.model()
    }

    pub fn settings(&self) -> QnapSettings {
        self.inner.lock().unwrap().settings.clone()
    }

    /// Runs a Super I/O worker: `f` runs with no GPIO access from this process (the chip's
    /// configuration mode is one state) and with the lock free for the worker. Status, mute
    /// and everything else keep working meanwhile: the state mutex is not held.
    pub fn pause_for_worker<T>(&self, f: impl FnOnce() -> T) -> T {
        let _one = self.worker_gate.lock().unwrap();
        self.paused.store(true, Ordering::Release);
        // waits for an access already under way; those after it see the flag
        drop(self.inner.lock().unwrap());
        drop(self.lock.lock().unwrap().take());
        let r = f();
        if let Some(p) = &self.lock_path {
            match flock(p) {
                Ok(l) => *self.lock.lock().unwrap() = Some(l),
                Err(e) => tracing::warn!("qnap: {e}"),
            }
        }
        self.paused.store(false, Ordering::Release);
        let mut g = self.inner.lock().unwrap();
        self.write_outputs(&mut g, Instant::now());
        drop(g);
        self.kick();
        r
    }

    /// The user's confirmation of the mapping: `typed` must be the model's short name.
    pub fn confirm_mapping(&self, typed: &str) -> Result<(), String> {
        let m = self.model();
        if typed.trim() != m.short {
            return Err(format!("type {} to confirm", m.short));
        }
        if let Some(d) = &self.state_dir {
            let text = self.confirmation.as_ref().ok_or("the machine's MAC addresses cannot be read")?;
            std::fs::write(d.join(CONFIRM_FILE), text).map_err(|e| format!("{CONFIRM_FILE}: {e}"))?;
        }
        let mut g = self.inner.lock().unwrap();
        g.mapping_ok = true;
        self.write_outputs(&mut g, Instant::now());
        drop(g);
        self.kick();
        Ok(())
    }

    /// Takes the confirmation back: the LED lines are released.
    pub fn revoke_mapping(&self) -> Result<(), String> {
        if let Some(d) = &self.state_dir {
            match std::fs::remove_file(d.join(CONFIRM_FILE)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{CONFIRM_FILE}: {e}")),
            }
        }
        let mut g = self.inner.lock().unwrap();
        g.mapping_ok = self.model().verified;
        self.release_if_stopped(&mut g);
        drop(g);
        self.kick();
        Ok(())
    }

    pub fn mapping_confirmed(&self) -> bool {
        self.inner.lock().unwrap().mapping_ok
    }

    /// New settings (the configuration apply, the start of rynasd).
    pub fn apply(&self, settings: QnapSettings) {
        let mut g = self.inner.lock().unwrap();
        g.settings = settings;
        self.update_alarm(&mut g);
        self.release_if_stopped(&mut g);
        self.write_outputs(&mut g, Instant::now());
        drop(g);
        // a button given an action, a blink, an alarm: a sleeping worker has work again
        self.kick();
    }

    /// Control went off: the lines go back (their level stays, nothing is written).
    fn release_if_stopped(&self, g: &mut Inner) {
        if g.driving(self.confirmed.gpio_loaded()) {
            return;
        }
        // nothing blinks and nothing is tried again while nothing is driven, also when every
        // write had failed: either would keep the worker awake for nothing
        g.any_blink = false;
        g.write_failed = false;
        g.retry_at = None;
        g.retry_wait = Duration::ZERO;
        if g.written.is_empty() {
            return;
        }
        g.written.clear();
        for l in g.led_lines.clone() {
            g.gpio.release(&chip_label(l), l.offset);
        }
    }

    /// New disk state from the storage service. A disk with no verdict keeps its last one (a
    /// disk that fell asleep has not recovered), and its serial when this check has none.
    pub fn set_bays(&self, mut bays: Vec<BayState>) {
        let mut g = self.inner.lock().unwrap();
        for b in &mut bays {
            if let Some(o) = g.bays.iter().find(|o| o.bay == b.bay && o.device == b.device) {
                if b.health == HealthVerdict::Unknown {
                    b.health = o.health;
                }
                if b.serial.is_empty() {
                    b.serial = o.serial.clone();
                }
            }
        }
        g.bays = bays;
        let before = g.muted.clone();
        let bays = g.bays.clone();
        // a mute of an older version names the disk by its kernel name: taken over while the
        // name still matches the disk in that bay
        for b in bays.iter().filter(|b| !b.serial.is_empty() && !b.device.is_empty()) {
            if g.muted.remove(&format!("{}:{}", b.bay, b.device)) {
                g.muted.insert(mute_key(b));
            }
        }
        // a mute goes only on a verdict: the disk recovered or another one is in the bay. No
        // verdict yet (the first check after a restart) says nothing, and neither does a disk
        // the check has not named.
        g.muted.retain(|k| {
            bays.iter().find(|b| k.starts_with(&format!("{}:", b.bay))).is_none_or(|b| {
                let same_disk = *k == mute_key(b) || (b.serial.is_empty() && !b.device.is_empty());
                same_disk && matches!(b.health, HealthVerdict::Failing | HealthVerdict::Unknown)
            })
        });
        if g.muted != before {
            self.persist_muted(&g);
        }
        self.update_alarm(&mut g);
        self.write_outputs(&mut g, Instant::now());
        drop(g);
        self.kick();
    }

    /// The alarm sounds for a failed disk nobody muted, while the setting is on.
    fn update_alarm(&self, g: &mut Inner) {
        let wanted = g.settings.beep_on_disk_failure
            && g.bays.iter().any(|b| b.health == HealthVerdict::Failing && !is_muted(&g.muted, b));
        if wanted && !g.alarm {
            g.alarm_at = None;
        }
        if !wanted && g.alarm {
            self.beep_stop.store(true, Ordering::Release);
        }
        g.alarm = wanted;
    }

    fn persist_muted(&self, g: &Inner) {
        let Some(d) = &self.state_dir else { return };
        let mut list: Vec<&str> = g.muted.iter().map(String::as_str).collect();
        list.sort_unstable();
        if let Err(e) = std::fs::write(d.join(MUTE_FILE), list.join("\n")) {
            tracing::warn!("qnap: {MUTE_FILE}: {e}");
        }
    }

    /// Writes the lines whose level must change; `now` schedules the next attempt when a
    /// write fails.
    fn write_outputs(&self, g: &mut Inner, now: Instant) {
        if !g.driving(self.confirmed.gpio_loaded()) || self.paused.load(Ordering::Acquire) {
            return;
        }
        let want = outputs(&g.settings, &g.bays, g.fast, g.slow);
        let m = self.confirmed.model();
        let mut lines: Vec<(Line, bool)> = vec![
            (m.status_green, level(m.status_green, want.status_green)),
            (m.status_red, level(m.status_red, want.status_red)),
            (m.usb_led, level(m.usb_led, want.usb)),
        ];
        for (l, high) in m.brightness.iter().zip(want.brightness) {
            lines.push((*l, high));
        }
        for (i, b) in m.bays.iter().enumerate() {
            let on = want.bays.get(i).copied().unwrap_or(false);
            lines.push((b.err_led, level(b.err_led, on)));
        }
        // only the LEDs this case has and rynas drives: a missing LED's blink (a warning disk
        // on a case without bay LEDs) must not keep the worker at the fast pace
        let drives = |l: Line| g.led_lines.contains(&l);
        let any_blink = (want.status_blinks && (drives(m.status_green) || drives(m.status_red)))
            || (want.usb_blinks && drives(m.usb_led))
            || m.bays.iter().zip(&want.bay_blinks).any(|(b, &blinks)| blinks && drives(b.err_led));
        g.any_blink = any_blink;
        let mut failed = false;
        for (l, high) in lines {
            if !g.led_lines.contains(&l) || g.written.get(&l) == Some(&high) {
                continue;
            }
            match g.gpio.write(&chip_label(l), l.offset, high) {
                Ok(()) => {
                    g.written.insert(l, high);
                }
                Err(e) => {
                    g.written.remove(&l);
                    if !g.write_failed {
                        tracing::warn!("qnap: LED write: {e}");
                    }
                    failed = true;
                }
            }
        }
        if !failed {
            g.retry_at = None;
            g.retry_wait = Duration::ZERO;
        } else if g.retry_at.is_none_or(|t| now >= t) {
            // the first failure, or the attempt again failed too: the next one waits longer
            g.retry_wait = if g.retry_wait.is_zero() { RETRY_FIRST } else { (g.retry_wait * 2).min(RETRY_MAX) };
            g.retry_at = Some(now + g.retry_wait);
        }
        g.write_failed = failed;
    }

    /// One step of the worker: buttons, blink, retries, the alarm's repeat. Returns how long to
    /// wait before the next one: [`POLL`] while an LED blinks or a button is moving (pressed,
    /// or a level not yet stable), [`IDLE_POLL`] while a usable button has an action (fewer
    /// wake-ups on a quiet box), else until a failed write is tried again or the alarm
    /// repeats. `None` when nothing is due at all (no GPIO driver, every button ignored or
    /// unusable, nothing blinking, no retry, no alarm): the worker then sleeps until
    /// [`Controller::kick`].
    pub fn tick(&self, now: Instant) -> Option<Duration> {
        let n = self.tick_no.fetch_add(1, Ordering::Relaxed);
        let m = self.confirmed.model();
        let polling = || self.confirmed.gpio_loaded() && !self.paused.load(Ordering::Acquire);
        let stopped = self.stopped.load(Ordering::SeqCst);
        let mut buttons = vec![(m.reset_button, true, "reset")];
        if m.usb_copy_button_fitted {
            buttons.push((m.usb_copy_button, false, "usb_copy"));
        }
        let mut events = Vec::new();
        let mut sound = false;
        let mut g = self.inner.lock().unwrap();
        // a level that just changed is confirmed by a second read a moment later (the chip
        // has no interrupts): a short tap seen once at the idle pace still counts. The lock
        // is given back for that moment, so status, apply and reload do not wait behind it.
        let mut confirm = Vec::new();
        if polling() {
            for &(line, reset, name) in &buttons {
                match self.first_read(&mut g, line, reset, now) {
                    FirstRead::Held(ms) => events.extend(self.button_event(&mut g, reset, name, ms, now)),
                    FirstRead::Confirm => confirm.push((line, reset, name)),
                    FirstRead::Nothing => {}
                }
            }
        }
        if !confirm.is_empty() {
            drop(g);
            std::thread::sleep(CONFIRM);
            g = self.inner.lock().unwrap();
            if polling() {
                for (line, reset, name) in confirm {
                    if let Some(ms) = read_button(&mut g, line).and_then(|p| poll_button(button(&mut g, reset), p, now + CONFIRM)) {
                        events.extend(self.button_event(&mut g, reset, name, ms, now));
                    }
                }
            }
        }
        if polling() {
            g.fast = !g.fast;
            if n.is_multiple_of(SLOW_TICKS) {
                g.slow = !g.slow;
            }
            if g.any_blink || (g.write_failed && g.retry_at.is_none_or(|t| now >= t)) {
                self.write_outputs(&mut g, now);
            }
        }
        // rynasd is stopping: the worker still ticks until the process ends, silently
        if g.alarm && !stopped && g.alarm_at.is_none_or(|t| now.duration_since(t) >= ALARM_REPEAT) {
            g.alarm_at = Some(now);
            sound = true;
        }
        let mut next = None;
        if polling() {
            let moving = buttons.iter().any(|&(_, reset, _)| button_moving(if reset { &g.reset } else { &g.usb_copy }));
            // a button worth reading: in its direction, and its press does something
            let wanted = buttons.iter().any(|&(line, reset, _)| {
                let action = if reset { g.settings.reset_button } else { g.settings.usb_copy_button };
                !g.wrong_direction.contains(&line) && action != ButtonAction::Ignore
            });
            if g.any_blink || moving {
                next = sooner(next, POLL);
            } else if wanted {
                next = sooner(next, IDLE_POLL);
            }
            if g.write_failed
                && g.driving(self.confirmed.gpio_loaded())
                && let Some(t) = g.retry_at
            {
                // never less than a poll: a retry that could not run must not spin the worker
                next = sooner(next, t.saturating_duration_since(now).max(POLL));
            }
        }
        if g.alarm
            && !stopped
            && let Some(t) = g.alarm_at
        {
            next = sooner(next, (t + ALARM_REPEAT).saturating_duration_since(now).max(POLL));
        }
        drop(g);
        if sound {
            // the vendor's broken-drive alert (mode 0xE); disk failure itself has no pattern in
            // the vendor code
            self.beep_async(BeepKind::RapidThree);
        }
        for e in events {
            (self.notify)(&e);
        }
        next
    }

    /// Something changed that may give the worker work (settings, disks, the mapping, the end
    /// of a Super I/O worker): its wait ends now, also an open-ended one.
    fn kick(&self) {
        *self.wake.lock().unwrap() = true;
        self.wake_cv.notify_one();
    }

    /// The worker's wait after a [`Controller::tick`]: `next`, cut short by a kick; with `None`
    /// until a kick. A kick that came while the worker was busy ends the wait at once.
    fn wait_for_work(&self, next: Option<Duration>) {
        let kicked = self.wake.lock().unwrap();
        let mut kicked = match next {
            Some(d) => self.wake_cv.wait_timeout_while(kicked, d, |k| !*k).unwrap().0,
            None => self.wake_cv.wait_while(kicked, |k| !*k).unwrap(),
        };
        *kicked = false;
    }

    /// A button's first read of a tick: a press released, a level that changed and wants its
    /// confirming read, or nothing.
    fn first_read(&self, g: &mut Inner, line: Line, reset: bool, now: Instant) -> FirstRead {
        if g.wrong_direction.contains(&line) {
            return FirstRead::Nothing;
        }
        let Some(pressed) = read_button(g, line) else { return FirstRead::Nothing };
        match poll_button(button(g, reset), pressed, now) {
            Some(ms) => FirstRead::Held(ms),
            None if button_moving_level(button(g, reset)) => FirstRead::Confirm,
            None => FirstRead::Nothing,
        }
    }

    /// A press of `held_ms` ended: kept in the recent events, and returned for a notification
    /// when the button's action asks for one (at most one per [`NOTIFY_MIN`]).
    fn button_event(&self, g: &mut Inner, reset: bool, name: &str, held_ms: u32, now: Instant) -> Option<ButtonEvent> {
        let action = if reset { g.settings.reset_button } else { g.settings.usb_copy_button };
        if action == ButtonAction::Ignore {
            return None;
        }
        let b = button(g, reset);
        let notify = action == ButtonAction::Notify && b.last_notified.is_none_or(|t| now.duration_since(t) >= NOTIFY_MIN);
        if notify {
            b.last_notified = Some(now);
        }
        let event = ButtonEvent {
            button: name.into(),
            at: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            held_ms,
        };
        g.events.push_back(event.clone());
        while g.events.len() > MAX_EVENTS {
            g.events.pop_front();
        }
        notify.then_some(event)
    }

    /// One pattern, in the background; a second one while it plays is dropped.
    pub fn beep_async(&self, kind: BeepKind) {
        if !self.speaker.available() || self.beeping.swap(true, Ordering::SeqCst) {
            return;
        }
        self.beep_stop.store(false, Ordering::SeqCst);
        // rynasd is stopping: read after clearing the stop flag, so that a shutdown at the same
        // moment is either seen here or stops the pattern itself (and waits for it to end)
        if self.stopped.load(Ordering::SeqCst) {
            self.beeping.store(false, Ordering::SeqCst);
            return;
        }
        let (speaker, hz, busy, stop) =
            (self.speaker.clone(), self.model().beep_hz, self.beeping.clone(), self.beep_stop.clone());
        let spawned = std::thread::Builder::new().name("qnap-beep".into()).stack_size(64 << 10).spawn(move || {
            play(speaker.as_ref(), kind, hz, &stop);
            busy.store(false, Ordering::SeqCst);
        });
        if let Err(e) = spawned {
            tracing::warn!("qnap: beep thread: {e}");
            self.beeping.store(false, Ordering::Release);
        }
    }

    /// Stops a sounding alarm, also in the middle of a pattern, until the failed disks change;
    /// whether one was sounding.
    pub fn mute(&self) -> bool {
        let mut g = self.inner.lock().unwrap();
        let keys: Vec<String> =
            g.bays.iter().filter(|b| b.health == HealthVerdict::Failing).map(mute_key).collect();
        g.muted.extend(keys);
        self.persist_muted(&g);
        self.beep_stop.store(true, Ordering::Release);
        std::mem::take(&mut g.alarm)
    }

    /// rynasd is stopping: no tone may outlive it. `pcspkr` has no timeout, and the worker keeps
    /// ticking until the process ends: no pattern starts from here on, the one under way is
    /// stopped and waited for (it ends within one wait step), then the speaker is silenced.
    pub fn shutdown(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.beep_stop.store(true, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_millis(200);
        while self.beeping.load(Ordering::SeqCst) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.speaker.stop();
    }

    pub fn beeper_available(&self) -> bool {
        self.speaker.available()
    }

    pub fn status(&self) -> QnapStatus {
        let g = self.inner.lock().unwrap();
        let m = self.model();
        let loaded = self.confirmed.gpio_loaded();
        let led_feature = |id: &str, lines: &[Line]| {
            let reason = if !loaded {
                "driver_missing"
            } else if lines.iter().any(|l| g.wrong_direction.contains(l)) {
                "wrong_direction"
            } else if !g.mapping_ok {
                "mapping_unconfirmed"
            } else if !g.settings.led_control {
                "led_control_off"
            } else if g.write_failed && lines.iter().any(|l| !g.written.contains_key(l)) {
                "write_failed"
            } else {
                ""
            };
            feature(id, reason)
        };
        let button_feature = |id: &str, l: Line| {
            let reason = if !loaded {
                "driver_missing"
            } else if g.wrong_direction.contains(&l) {
                "wrong_direction"
            } else {
                ""
            };
            feature(id, reason)
        };
        let bay_lines: Vec<Line> = m.bays.iter().map(|b| b.err_led).collect();
        let features = vec![
            led_feature("status_led", &[m.status_green, m.status_red]),
            led_feature("led_brightness", &m.brightness),
            if m.disk_leds_fitted { led_feature("disk_leds", &bay_lines) } else { feature("disk_leds", "not_fitted") },
            if m.usb_led_fitted { led_feature("usb_led", &[m.usb_led]) } else { feature("usb_led", "not_fitted") },
            button_feature("reset_button", m.reset_button),
            if m.usb_copy_button_fitted { button_feature("usb_copy_button", m.usb_copy_button) } else { feature("usb_copy_button", "not_fitted") },
            feature("buzzer", if self.speaker.available() { "" } else { "no_speaker" }),
        ];
        let want = outputs(&g.settings, &g.bays, g.fast, g.slow);
        let driven = g.driving(loaded);
        let bays = g
            .bays
            .iter()
            .map(|b| {
                let (on, blinks) = if g.settings.disk_leds { bay_led(b) } else { (false, false) };
                let line = m.bays.iter().find(|x| x.bay == b.bay).map(|x| x.err_led);
                BayLed {
                    bay: b.bay,
                    device: b.device.clone(),
                    led: if !on {
                        "off"
                    } else if blinks {
                        "blink"
                    } else {
                        "on"
                    }
                    .into(),
                    driven: driven && line.is_some_and(|l| g.written.contains_key(&l)),
                }
            })
            .collect();
        let usable = |l: Line| !g.wrong_direction.contains(&l);
        QnapStatus {
            model: m.display.into(),
            short_model: m.short.into(),
            verified: m.verified,
            mapping_confirmed: g.mapping_ok,
            features,
            status_led: if driven && usable(m.status_green) && usable(m.status_red) {
                want.status_word.into()
            } else {
                String::new()
            },
            bays,
            usb_led: if driven && usable(m.usb_led) { usb_word(g.settings.usb_led).into() } else { String::new() },
            events: g.events.iter().cloned().collect(),
            alarm: g.alarm,
        }
    }
}

fn usb_word(u: UsbLed) -> &'static str {
    match u {
        UsbLed::Off => "off",
        UsbLed::On => "on",
        UsbLed::Blink => "blink",
    }
}

/// The earlier of a wait already chosen and `d`.
fn sooner(next: Option<Duration>, d: Duration) -> Option<Duration> {
    Some(next.map_or(d, |n| n.min(d)))
}

fn feature(id: &str, reason: &str) -> Feature {
    Feature { id: id.into(), available: reason.is_empty(), reason: reason.into() }
}

/// Waits `ms`, in short steps: false when told to stop.
fn wait(ms: u32, stop: &AtomicBool) -> bool {
    const STEP: u32 = 20;
    let mut left = ms;
    while left > 0 {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        let d = left.min(STEP);
        std::thread::sleep(Duration::from_millis(d.into()));
        left -= d;
    }
    !stop.load(Ordering::Acquire)
}

fn play(speaker: &dyn Speaker, kind: BeepKind, hz: u32, stop: &AtomicBool) {
    for (on, off) in beep::pattern(kind) {
        // muted or stopping between two tones (wait() saw it already) or before the first
        if stop.load(Ordering::Acquire) {
            return;
        }
        if let Err(e) = speaker.start(hz) {
            tracing::warn!("qnap: beep: {e}");
            return;
        }
        let go_on = wait(*on, stop);
        speaker.stop();
        if !go_on || !wait(*off, stop) {
            return;
        }
    }
}

/// The worker: polls while there is something to poll, sleeps until kicked otherwise, until
/// the process ends.
pub fn spawn(ctl: Arc<Controller>) {
    let run = move || {
        loop {
            let next = ctl.tick(Instant::now());
            ctl.wait_for_work(next);
        }
    };
    if let Err(e) = std::thread::Builder::new().name("qnap-hw".into()).stack_size(128 << 10).spawn(run) {
        tracing::error!("qnap: worker thread: {e}");
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::gpio::{ChipInfo, MemoryGpio};
    use crate::model::{MODELS, testing::fake_hs251};
    use std::sync::Mutex as M;

    /// Records `(hz)` of each start, and 0 for each stop.
    #[derive(Default)]
    pub struct Rec(pub M<Vec<u32>>);
    impl Speaker for Rec {
        fn start(&self, hz: u32) -> Result<(), String> {
            self.0.lock().unwrap().push(hz);
            Ok(())
        }
        fn stop(&self) {
            self.0.lock().unwrap().push(0);
        }
    }

    pub fn fake_gpio() -> MemoryGpio {
        let chips = MODELS[0]
            .gpio_banks
            .iter()
            .enumerate()
            .map(|(i, n)| ChipInfo { label: format!("gpio-f7188x-{i}"), lines: *n })
            .collect();
        let g = MemoryGpio::new(chips);
        let m = &MODELS[0];
        let mut out = vec![m.status_green, m.status_red, m.usb_led, m.bays[0].err_led, m.bays[1].err_led];
        out.extend(m.brightness);
        for l in out {
            g.set_direction(&chip_label(l), l.offset, Direction::Output);
            g.set_level(&chip_label(l), l.offset, true);
        }
        g
    }

    type Notified = Arc<M<Vec<ButtonEvent>>>;

    /// The HS-251 as if its case had every LED the vendor's model file names and the mapping
    /// were still untested, so that the controller's handling of bay and USB LEDs and of the
    /// user's confirmation is tested.
    static ALL_LEDS: Model =
        Model { disk_leds_fitted: true, usb_led_fitted: true, usb_copy_button_fitted: true, verified: false, ..MODELS[0] };

    fn ctl_in(gpio: &MemoryGpio, state: Option<PathBuf>) -> (Controller, Arc<Rec>, Notified) {
        ctl_for(&ALL_LEDS, gpio, state)
    }

    fn ctl_for(m: &'static Model, gpio: &MemoryGpio, state: Option<PathBuf>) -> (Controller, Arc<Rec>, Notified) {
        let d = tempfile::tempdir().unwrap();
        fake_hs251(d.path(), Some("f71869a"));
        let mut g = gpio.clone();
        let c = confirm(d.path(), m, &mut g).unwrap();
        let rec = Arc::new(Rec::default());
        let notified: Notified = Arc::new(M::new(Vec::new()));
        let n = notified.clone();
        let ctl = Controller::new(
            c,
            d.path(),
            Box::new(gpio.clone()),
            rec.clone(),
            Box::new(move |e| n.lock().unwrap().push(e.clone())),
            state,
            None,
        );
        (ctl, rec, notified)
    }

    fn ctl(gpio: &MemoryGpio) -> (Controller, Arc<Rec>, Notified) {
        ctl_in(gpio, None)
    }

    /// LED control on, mapping confirmed.
    fn driving(gpio: &MemoryGpio, s: QnapSettings) -> (Controller, Arc<Rec>, Notified) {
        let r = ctl(gpio);
        r.0.confirm_mapping("HS-251").unwrap();
        r.0.apply(QnapSettings { led_control: true, ..s });
        r
    }

    fn bay(n: u32, health: HealthVerdict) -> BayState {
        BayState { bay: n, device: format!("sd{n}"), serial: format!("SN{n}"), health }
    }

    fn wait_idle(c: &Controller) {
        for _ in 0..200 {
            if !c.beeping.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("beep did not end");
    }

    #[test]
    fn wrong_chip_or_layout_never_confirms() {
        let d = tempfile::tempdir().unwrap();
        fake_hs251(d.path(), Some("f71869"));
        let mut g = fake_gpio();
        assert_eq!(confirm(d.path(), &MODELS[0], &mut g), Err(ConfirmError::ChipMismatch));
        let d = tempfile::tempdir().unwrap();
        fake_hs251(d.path(), None);
        assert_eq!(confirm(d.path(), &MODELS[0], &mut g), Err(ConfirmError::ChipUnknown));
        let d = tempfile::tempdir().unwrap();
        fake_hs251(d.path(), Some("f71869a"));
        let mut other = MemoryGpio::new(vec![ChipInfo { label: "gpio-f7188x-0".into(), lines: 8 }]);
        assert_eq!(confirm(d.path(), &MODELS[0], &mut other), Err(ConfirmError::BanksMismatch));
        assert!(g.writes().is_empty() && other.writes().is_empty());
    }

    #[test]
    fn an_unreadable_chip_list_confirms_nothing() {
        let d = tempfile::tempdir().unwrap();
        fake_hs251(d.path(), Some("f71869a"));
        let mut g = fake_gpio();
        g.set_fail_chips(true);
        assert_eq!(confirm(d.path(), &MODELS[0], &mut g), Err(ConfirmError::GpioUnreadable));
    }

    #[test]
    fn nothing_written_until_control_is_on_and_confirmed() {
        let gpio = fake_gpio();
        let (c, ..) = ctl(&gpio);
        c.apply(QnapSettings::default());
        c.set_bays(vec![bay(1, HealthVerdict::Failing), bay(2, HealthVerdict::Healthy)]);
        c.tick(Instant::now());
        assert!(gpio.writes().is_empty(), "led_control is off by default");
        // the switch alone is not enough on an unverified model
        c.apply(QnapSettings { led_control: true, ..Default::default() });
        c.tick(Instant::now());
        assert!(gpio.writes().is_empty(), "no confirmation of the mapping yet");
        assert_eq!(c.status().status_led, "");
        assert!(c.status().features.iter().any(|f| f.id == "status_led" && f.reason == "mapping_unconfirmed"));
        // the UI must not claim the LED is lit
        assert!(!c.status().bays[0].driven);
        assert!(c.confirm_mapping("HS-253").is_err() && gpio.writes().is_empty());
        c.confirm_mapping("HS-251").unwrap();
        assert!(!gpio.writes().is_empty() && c.status().mapping_confirmed);
        assert!(c.status().bays[0].driven);
    }

    #[test]
    fn the_confirmation_survives_a_restart_and_can_be_taken_back() {
        let st = tempfile::tempdir().unwrap();
        let gpio = fake_gpio();
        let (c, ..) = ctl_in(&gpio, Some(st.path().into()));
        assert!(!c.mapping_confirmed());
        c.confirm_mapping("HS-251").unwrap();
        let (c2, ..) = ctl_in(&gpio, Some(st.path().into()));
        assert!(c2.mapping_confirmed());
        c2.revoke_mapping().unwrap();
        let (c3, ..) = ctl_in(&gpio, Some(st.path().into()));
        assert!(!c3.mapping_confirmed());
    }

    #[test]
    fn turning_control_off_releases_the_lines() {
        let gpio = fake_gpio();
        let (c, ..) = driving(&gpio, QnapSettings::default());
        assert!(!gpio.writes().is_empty() && gpio.released().is_empty());
        let writes = gpio.writes().len();
        c.apply(QnapSettings::default());
        assert!(gpio.released().iter().any(|(ch, l)| ch == "gpio-f7188x-6" && *l == 2));
        assert_eq!(gpio.writes().len(), writes, "off writes nothing");
    }

    #[test]
    fn active_low_status_led() {
        let gpio = fake_gpio();
        let (c, ..) = driving(&gpio, QnapSettings { status_led: StatusLed::Green, ..Default::default() });
        // green is lit: its line is low, the red line high
        assert_eq!(gpio.level("gpio-f7188x-6", 2), Some(false));
        assert_eq!(gpio.level("gpio-f7188x-6", 3), Some(true));
        assert_eq!(c.status().status_led, "green");
        let writes = gpio.writes().len();
        c.apply(QnapSettings { led_control: true, status_led: StatusLed::Green, ..Default::default() });
        assert_eq!(gpio.writes().len(), writes, "unchanged: no new write");
    }

    #[test]
    fn brightness_follows_the_vendor_levels() {
        assert_eq!(brightness_levels(100), [true; 4]);
        assert_eq!(brightness_levels(50), [false, true, false, true]);
        assert_eq!(brightness_levels(0), [false; 4]);
        let gpio = fake_gpio();
        let (c, ..) = driving(&gpio, QnapSettings { led_brightness: 50, ..Default::default() });
        let lv = |l: u32| gpio.level("gpio-f7188x-5", l);
        assert_eq!((lv(0), lv(1), lv(2), lv(3)), (Some(false), Some(true), Some(false), Some(true)));
        c.apply(QnapSettings { led_control: true, led_brightness: 0, ..Default::default() });
        assert_eq!((lv(0), lv(1), lv(2), lv(3)), (Some(false), Some(false), Some(false), Some(false)));
        assert!(c.status().features.iter().any(|f| f.id == "led_brightness" && f.available));
    }

    #[test]
    fn disk_state_drives_the_bay_leds_and_status() {
        let gpio = fake_gpio();
        let (c, ..) = driving(&gpio, QnapSettings::default());
        c.set_bays(vec![bay(1, HealthVerdict::Failing), bay(2, HealthVerdict::Healthy)]);
        assert_eq!(gpio.level("gpio-f7188x-7", 0), Some(false), "bay 1 error LED lit (active low)");
        assert_eq!(gpio.level("gpio-f7188x-7", 1), Some(true), "bay 2 dark");
        // Auto: a failed disk turns the status LED red
        assert_eq!(c.status().status_led, "red");
        assert_eq!(gpio.level("gpio-f7188x-6", 3), Some(false));
        assert_eq!(c.status().bays[0].led, "on");
        // a warning blinks
        let o = outputs(&QnapSettings::default(), &[bay(1, HealthVerdict::Warning)], false, true);
        assert!(o.any_blink && o.bays[0] && o.status_word == "red-blink");
        assert!(!outputs(&QnapSettings::default(), &[bay(1, HealthVerdict::Warning)], true, false).bays[0]);
        // the status LED blinks on the fast phase, the alternate mode on the slow one
        let s = QnapSettings { status_led: StatusLed::Alternate, ..Default::default() };
        assert!(outputs(&s, &[], false, true).status_green && outputs(&s, &[], true, false).status_red);
        let u = QnapSettings { usb_led: UsbLed::Blink, ..Default::default() };
        assert!(outputs(&u, &[], true, false).usb && !outputs(&u, &[], false, true).usb);
        c.set_bays(vec![bay(1, HealthVerdict::Healthy), bay(2, HealthVerdict::Healthy)]);
        assert_eq!(gpio.level("gpio-f7188x-7", 0), Some(true), "fixed: LED off again");
    }

    #[test]
    fn a_line_in_the_wrong_direction_is_never_driven() {
        let gpio = fake_gpio();
        gpio.set_direction("gpio-f7188x-7", 0, Direction::Input);
        let (c, ..) = driving(&gpio, QnapSettings::default());
        c.set_bays(vec![bay(1, HealthVerdict::Failing), bay(2, HealthVerdict::Failing)]);
        assert!(gpio.writes().iter().all(|(ch, l, _)| !(ch == "gpio-f7188x-7" && *l == 0)));
        assert!(gpio.writes().iter().any(|(ch, l, _)| ch == "gpio-f7188x-7" && *l == 1));
        assert!(c.status().features.iter().any(|f| f.id == "disk_leds" && f.reason == "wrong_direction"));
        assert!(!c.status().bays[0].driven && c.status().bays[1].driven);
    }

    /// The real HS-251 has no bay or USB LED: their lines are never written, and the status
    /// says why.
    #[test]
    fn a_missing_led_is_never_written() {
        let gpio = fake_gpio();
        let (c, ..) = ctl_for(&MODELS[0], &gpio, None);
        c.confirm_mapping("HS-251").unwrap();
        c.apply(QnapSettings { led_control: true, disk_leds: true, usb_led: UsbLed::On, ..Default::default() });
        c.set_bays(vec![bay(1, HealthVerdict::Failing), bay(2, HealthVerdict::Failing)]);
        let m = &MODELS[0];
        let missing = [m.usb_led, m.bays[0].err_led, m.bays[1].err_led];
        assert!(gpio.writes().iter().all(|(ch, l, _)| !missing.iter().any(|x| chip_label(*x) == *ch && x.offset == *l)));
        assert!(gpio.writes().iter().any(|(ch, l, _)| chip_label(m.status_red) == *ch && m.status_red.offset == *l), "the status LED is still driven");
        let f = c.status().features;
        assert!(f.iter().any(|f| f.id == "disk_leds" && f.reason == "not_fitted"));
        assert!(f.iter().any(|f| f.id == "usb_led" && f.reason == "not_fitted"));
    }

    /// On the HS-251 the BIOS leaves the copy button's line an output, and the case has no
    /// such button (QNAP's specification lists power and reset only): it is reported as not
    /// fitted, never `wrong_direction`, and the reset button still works.
    #[test]
    fn the_hs251_copy_line_left_an_output_is_not_a_wrong_direction() {
        let gpio = fake_gpio();
        let m = &MODELS[0];
        gpio.set_direction(&chip_label(m.usb_copy_button), m.usb_copy_button.offset, Direction::Output);
        gpio.set_direction(&chip_label(m.reset_button), m.reset_button.offset, Direction::Input);
        let (c, ..) = ctl_for(&MODELS[0], &gpio, None);
        let f = c.status().features;
        let reason = |id: &str| f.iter().find(|x| x.id == id).map(|x| x.reason.clone());
        assert_eq!(reason("usb_copy_button").as_deref(), Some("not_fitted"));
        assert_eq!(reason("reset_button").as_deref(), Some(""));
        assert!(f.iter().all(|x| x.reason != "wrong_direction"), "{f:?}");
    }

    /// rynasd's first storage check comes a minute after it starts (and none while the
    /// inventory fails): the bays' disks are read from sysfs as soon as the controller exists.
    #[test]
    fn bays_know_their_disks_before_the_first_storage_check() {
        let d = tempfile::tempdir().unwrap();
        fake_hs251(d.path(), Some("f71869a"));
        crate::model::testing::hs251_disks(d.path());
        let gpio = fake_gpio();
        let mut g = gpio.clone();
        let c = confirm(d.path(), &MODELS[0], &mut g).unwrap();
        let ctl = Controller::new(c, d.path(), Box::new(gpio), Arc::new(Rec::default()), Box::new(|_| {}), None, None);
        let bays: Vec<_> = ctl.status().bays.iter().map(|b| (b.bay, b.device.clone())).collect();
        assert_eq!(bays, vec![(1, "sdb".to_string()), (2, "sda".to_string())]);
    }

    #[test]
    fn a_failed_write_is_tried_again_and_reported() {
        let gpio = fake_gpio();
        gpio.set_fail_write(true);
        let (c, ..) = driving(&gpio, QnapSettings::default());
        assert!(c.status().features.iter().any(|f| f.id == "status_led" && f.reason == "write_failed"));
        assert!(!c.status().bays[0].driven);
        gpio.set_fail_write(false);
        let t = Instant::now();
        c.tick(t + RETRY_FIRST);
        assert_eq!(gpio.level("gpio-f7188x-6", 2), Some(false));
        assert!(c.status().features.iter().any(|f| f.id == "status_led" && f.available));
    }

    /// A line that always fails: tried less and less often, so that it does not keep the
    /// worker awake; once it works, nothing is due any more.
    #[test]
    fn a_write_that_keeps_failing_is_tried_less_and_less_often() {
        let gpio = fake_gpio();
        gpio.set_fail_write(true);
        let quiet = QnapSettings { reset_button: ButtonAction::Ignore, usb_copy_button: ButtonAction::Ignore, ..Default::default() };
        let (c, ..) = driving(&gpio, quiet);
        let t = Instant::now();
        let first = c.tick(t).unwrap();
        assert!(first <= RETRY_FIRST, "{first:?}");
        let mut at = t + RETRY_FIRST;
        let mut waits = Vec::new();
        for _ in 0..8 {
            let w = c.tick(at).unwrap();
            waits.push(w.as_secs());
            at += w;
        }
        assert_eq!(waits, [2, 4, 8, 16, 32, 60, 60, 60]);
        gpio.set_fail_write(false);
        assert_eq!(c.tick(at), None);
        assert_eq!(gpio.level("gpio-f7188x-6", 2), Some(false));
    }

    #[test]
    fn button_press_and_debounce() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut b = Button::default();
        // released at start (unpressed), stable, then a press held 300 ms
        for ms in [0, 100] {
            assert_eq!(poll_button(&mut b, false, at(ms)), None);
        }
        assert_eq!(poll_button(&mut b, true, at(200)), None);
        assert_eq!(poll_button(&mut b, true, at(300)), None);
        assert_eq!(poll_button(&mut b, false, at(400)), None);
        assert_eq!(poll_button(&mut b, false, at(500)), Some(200));
        // a one-poll glitch is no press
        let mut b = Button::default();
        for ms in [0, 100] {
            poll_button(&mut b, false, at(ms));
        }
        assert_eq!(poll_button(&mut b, true, at(200)), None);
        assert_eq!(poll_button(&mut b, false, at(300)), None);
        assert_eq!(poll_button(&mut b, false, at(400)), None);
        // held at start: ignored until released
        let mut b = Button::default();
        for ms in [0, 100, 200] {
            assert_eq!(poll_button(&mut b, true, at(ms)), None);
        }
        for ms in [300, 400] {
            assert_eq!(poll_button(&mut b, false, at(ms)), None);
        }
    }

    fn press(gpio: &MemoryGpio, c: &Controller, label: &str, line: u32, t: Instant) {
        for (i, high) in [true, true, false, false, true, true].iter().enumerate() {
            gpio.set_level(label, line, *high);
            c.tick(t + Duration::from_millis(125 * i as u64));
        }
    }

    #[test]
    fn the_worker_slows_down_on_a_quiet_box() {
        let gpio = fake_gpio();
        let m = &MODELS[0];
        let label = chip_label(m.reset_button);
        gpio.set_direction(&label, m.reset_button.offset, Direction::Input);
        gpio.set_direction(&chip_label(m.usb_copy_button), m.usb_copy_button.offset, Direction::Input);
        gpio.set_level(&chip_label(m.usb_copy_button), m.usb_copy_button.offset, true);
        let (c, _, _) = ctl(&gpio);
        c.apply(QnapSettings::default());
        let t = Instant::now();
        // released (active low: high) and stable: the idle pace, unless an LED blinks
        gpio.set_level(&label, m.reset_button.offset, true);
        let mut wait = Some(POLL);
        for i in 0..4 {
            wait = c.tick(t + Duration::from_millis(250 * i));
        }
        let blinking = c.inner.lock().unwrap().any_blink;
        assert_eq!(wait, Some(if blinking { POLL } else { IDLE_POLL }));
        // pressed: fast until released and stable again
        gpio.set_level(&label, m.reset_button.offset, false);
        assert_eq!(c.tick(t + Duration::from_millis(1000)), Some(POLL));
        assert_eq!(c.tick(t + Duration::from_millis(1125)), Some(POLL));
        assert!(!button_moving(&Button { pressed: Some(false), seen: Some(false), ..Default::default() }));
        assert!(button_moving(&Button { pressed: Some(false), seen: Some(true), ..Default::default() }));
        assert!(button_moving(&Button { pressed: Some(true), seen: Some(true), ..Default::default() }));
        // a line that cannot be read never keeps the worker fast
        assert!(!button_moving(&Button::default()));
    }

    /// No button worth reading, nothing blinking, no retry: the worker sleeps until something
    /// changes; an alarm wakes it for its next repeat only.
    #[test]
    fn the_worker_sleeps_when_nothing_is_due() {
        let gpio = fake_gpio();
        let (c, ..) = ctl(&gpio);
        let quiet = QnapSettings { reset_button: ButtonAction::Ignore, usb_copy_button: ButtonAction::Ignore, ..Default::default() };
        c.apply(quiet.clone());
        let t = Instant::now();
        assert_eq!(c.tick(t), None);
        assert_eq!(c.tick(t + IDLE_POLL), None);
        // a button given an action again: the apply wakes a sleeping worker, and it polls
        c.wait_for_work(Some(Duration::ZERO));
        c.apply(QnapSettings::default());
        let start = Instant::now();
        c.wait_for_work(Some(Duration::from_secs(5)));
        assert!(start.elapsed() < Duration::from_secs(1), "the apply did not wake the worker");
        assert_eq!(c.tick(t + IDLE_POLL * 2), Some(IDLE_POLL));
        // only an alarm: woken when it repeats
        c.apply(quiet);
        c.set_bays(vec![bay(1, HealthVerdict::Failing)]);
        assert_eq!(c.tick(t + IDLE_POLL * 3), Some(ALARM_REPEAT));
        assert!(c.mute());
        assert_eq!(c.tick(t + IDLE_POLL * 4), None);
    }

    /// A warning disk or a blinking USB LED on a case without those LEDs: nothing blinks, so
    /// the worker keeps the quiet pace.
    #[test]
    fn a_missing_led_never_counts_as_blinking() {
        let gpio = fake_gpio();
        let (c, ..) = ctl_for(&MODELS[0], &gpio, None);
        c.confirm_mapping("HS-251").unwrap();
        c.apply(QnapSettings { led_control: true, status_led: StatusLed::Green, usb_led: UsbLed::Blink, ..Default::default() });
        c.set_bays(vec![bay(1, HealthVerdict::Warning), bay(2, HealthVerdict::Healthy)]);
        assert!(!c.inner.lock().unwrap().any_blink);
        assert_eq!(c.tick(Instant::now()), Some(IDLE_POLL));
        // the same on a case that has them: the fast pace
        let gpio = fake_gpio();
        let (c, ..) = driving(&gpio, QnapSettings { status_led: StatusLed::Green, ..Default::default() });
        c.set_bays(vec![bay(1, HealthVerdict::Warning), bay(2, HealthVerdict::Healthy)]);
        assert!(c.inner.lock().unwrap().any_blink);
        assert_eq!(c.tick(Instant::now()), Some(POLL));
    }

    #[test]
    fn a_tap_seen_by_one_poll_counts() {
        let gpio = fake_gpio();
        let m = &MODELS[0];
        let label = chip_label(m.reset_button);
        gpio.set_direction(&label, m.reset_button.offset, Direction::Input);
        gpio.set_direction(&chip_label(m.usb_copy_button), m.usb_copy_button.offset, Direction::Input);
        gpio.set_level(&chip_label(m.usb_copy_button), m.usb_copy_button.offset, true);
        let (c, _, _) = ctl(&gpio);
        c.apply(QnapSettings::default());
        let t = Instant::now();
        // released (active low: high), known after one poll and its confirming read
        gpio.set_level(&label, m.reset_button.offset, true);
        c.tick(t);
        // pressed during one poll only, released by the next one (250 ms later)
        gpio.set_level(&label, m.reset_button.offset, false);
        c.tick(t + IDLE_POLL);
        gpio.set_level(&label, m.reset_button.offset, true);
        c.tick(t + IDLE_POLL * 2);
        let ev = c.status().events;
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert_eq!(ev[0].button, "reset");
        // a read that bounces back before the confirming read is no press
        let mut b = Button { pressed: Some(false), seen: Some(false), ..Default::default() };
        assert_eq!(poll_button(&mut b, true, t), None);
        assert!(button_moving_level(&b));
        assert_eq!(poll_button(&mut b, false, t + CONFIRM), None);
        assert_eq!(b.pressed, Some(false));
    }

    /// The confirming read waits [`CONFIRM`] without the controller's lock: status, apply and
    /// reload are not held up by a button that moves.
    #[test]
    fn the_confirming_read_waits_without_the_lock() {
        let gpio = fake_gpio();
        let m = &MODELS[0];
        let label = chip_label(m.reset_button);
        gpio.set_direction(&label, m.reset_button.offset, Direction::Input);
        gpio.set_direction(&chip_label(m.usb_copy_button), m.usb_copy_button.offset, Direction::Input);
        gpio.set_level(&chip_label(m.usb_copy_button), m.usb_copy_button.offset, true);
        let (c, _, _) = ctl(&gpio);
        c.apply(QnapSettings::default());
        let t = Instant::now();
        gpio.set_level(&label, m.reset_button.offset, true);
        c.tick(t);
        // pressed: the first read sees the new level, the confirming one follows CONFIRM later
        gpio.set_level(&label, m.reset_button.offset, false);
        let between = std::thread::scope(|s| {
            s.spawn(|| c.tick(t + IDLE_POLL));
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(g) = c.inner.try_lock() {
                    match (g.reset.seen, g.reset.count) {
                        // the lock taken between the two reads
                        (Some(true), 1) => break true,
                        // both reads done: the lock was never free between them
                        (Some(true), _) => break false,
                        _ => {}
                    }
                }
                assert!(Instant::now() < deadline, "the tick did not run");
                std::hint::spin_loop();
            }
        });
        assert!(between, "the lock was held through the confirming wait");
        assert_eq!(c.inner.lock().unwrap().reset.pressed, Some(true));
    }

    #[test]
    fn button_events_read_active_low_and_notify_only_when_asked() {
        let gpio = fake_gpio();
        let m = &MODELS[0];
        let label = chip_label(m.reset_button);
        gpio.set_direction(&label, m.reset_button.offset, Direction::Input);
        gpio.set_direction(&chip_label(m.usb_copy_button), m.usb_copy_button.offset, Direction::Input);
        // listed by default, no notification
        let (c, _, notified) = ctl(&gpio);
        c.apply(QnapSettings::default());
        let t = Instant::now();
        press(&gpio, &c, &label, m.reset_button.offset, t);
        assert!(notified.lock().unwrap().is_empty());
        assert_eq!(c.status().events[0].button, "reset");
        // ignore: not recorded
        let (c, _, notified) = ctl(&gpio);
        c.apply(QnapSettings { reset_button: ButtonAction::Ignore, ..Default::default() });
        press(&gpio, &c, &label, m.reset_button.offset, t);
        assert!(notified.lock().unwrap().is_empty() && c.status().events.is_empty());
        // a button press never writes a line
        assert!(gpio.writes().is_empty());
    }

    #[test]
    fn a_bouncing_button_notifies_once_a_minute() {
        let gpio = fake_gpio();
        let m = &MODELS[0];
        let label = chip_label(m.reset_button);
        gpio.set_direction(&label, m.reset_button.offset, Direction::Input);
        gpio.set_direction(&chip_label(m.usb_copy_button), m.usb_copy_button.offset, Direction::Input);
        let (c, _, notified) = ctl(&gpio);
        c.apply(QnapSettings { reset_button: ButtonAction::Notify, ..Default::default() });
        let t = Instant::now();
        for n in 0..5u64 {
            press(&gpio, &c, &label, m.reset_button.offset, t + Duration::from_secs(n));
        }
        assert_eq!(notified.lock().unwrap().len(), 1);
        assert_eq!(c.status().events.len(), 5, "all of them are still listed");
        press(&gpio, &c, &label, m.reset_button.offset, t + NOTIFY_MIN + Duration::from_secs(10));
        assert_eq!(notified.lock().unwrap().len(), 2);
    }

    #[test]
    fn alarm_starts_on_failure_and_mute_interrupts_it() {
        let gpio = fake_gpio();
        let (c, rec, _) = ctl(&gpio);
        c.apply(QnapSettings::default());
        let t = Instant::now();
        c.set_bays(vec![bay(1, HealthVerdict::Healthy), bay(2, HealthVerdict::Healthy)]);
        assert!(!c.status().alarm);
        c.set_bays(vec![bay(1, HealthVerdict::Failing), bay(2, HealthVerdict::Healthy)]);
        assert!(c.status().alarm);
        rec.0.lock().unwrap().clear();
        c.tick(t);
        for _ in 0..200 {
            if !rec.0.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // the tone from the vendor's divisor
        assert_eq!(rec.0.lock().unwrap().first(), Some(&800));
        assert!(c.mute());
        wait_idle(&c);
        // stopped well before the three tones of the pattern: one start, one silence
        assert_eq!(*rec.0.lock().unwrap(), vec![800, 0]);
        assert!(!c.status().alarm && !c.mute());
    }

    #[test]
    fn mute_survives_a_restart_until_the_failure_changes() {
        let st = tempfile::tempdir().unwrap();
        let gpio = fake_gpio();
        let (c, ..) = ctl_in(&gpio, Some(st.path().into()));
        c.apply(QnapSettings::default());
        c.set_bays(vec![bay(1, HealthVerdict::Failing)]);
        assert!(c.status().alarm);
        c.mute();
        let (c, ..) = ctl_in(&gpio, Some(st.path().into()));
        c.apply(QnapSettings::default());
        c.set_bays(vec![bay(1, HealthVerdict::Failing)]);
        assert!(!c.status().alarm, "still muted after a restart");
        // another disk failing is a new alarm
        c.set_bays(vec![bay(1, HealthVerdict::Failing), bay(2, HealthVerdict::Failing)]);
        assert!(c.status().alarm);
        // bay 1 recovered: its mute is forgotten, a new failure sounds again
        c.mute();
        c.set_bays(vec![bay(1, HealthVerdict::Healthy), bay(2, HealthVerdict::Failing)]);
        assert!(!c.status().alarm);
        c.set_bays(vec![bay(1, HealthVerdict::Failing), bay(2, HealthVerdict::Failing)]);
        assert!(c.status().alarm);
    }

    #[test]
    fn a_mute_outlives_a_first_check_with_no_verdict() {
        let st = tempfile::tempdir().unwrap();
        let gpio = fake_gpio();
        let (c, ..) = ctl_in(&gpio, Some(st.path().into()));
        c.apply(QnapSettings::default());
        c.set_bays(vec![bay(1, HealthVerdict::Failing)]);
        c.mute();
        // restart, and the first storage check has no verdict for the disk yet
        let (c, ..) = ctl_in(&gpio, Some(st.path().into()));
        c.apply(QnapSettings::default());
        c.set_bays(vec![bay(1, HealthVerdict::Unknown)]);
        c.set_bays(vec![bay(1, HealthVerdict::Failing)]);
        assert!(!c.status().alarm, "the verdict came later: still muted");
        // another disk in the bay is a new story
        c.set_bays(vec![BayState { bay: 1, device: "sdz".into(), serial: "SNZ".into(), health: HealthVerdict::Failing }]);
        assert!(c.status().alarm);
    }

    /// Kernel names follow the probe order: after a reboot the muted disk can come up under
    /// the other bay's name. The mute follows the drive's serial.
    #[test]
    fn a_mute_follows_the_disk_not_its_kernel_name() {
        let st = tempfile::tempdir().unwrap();
        let gpio = fake_gpio();
        let disk = |bay: u32, device: &str, serial: &str, health| BayState { bay, device: device.into(), serial: serial.into(), health };
        let (c, ..) = ctl_in(&gpio, Some(st.path().into()));
        c.apply(QnapSettings::default());
        c.set_bays(vec![disk(1, "sda", "WD-1", HealthVerdict::Failing), disk(2, "sdb", "WD-2", HealthVerdict::Healthy)]);
        assert!(c.mute());
        // reboot: the failing disk came up late, as sdb
        let (c, ..) = ctl_in(&gpio, Some(st.path().into()));
        c.apply(QnapSettings::default());
        c.set_bays(vec![disk(1, "sdb", "WD-1", HealthVerdict::Failing), disk(2, "sda", "WD-2", HealthVerdict::Healthy)]);
        assert!(!c.status().alarm, "the same drive: still muted");
        assert_eq!(std::fs::read_to_string(st.path().join(MUTE_FILE)).unwrap(), "1:WD-1");
        // before the storage check names the disks, a mute of the bay holds (md's failed
        // members are known at once)
        let (c, ..) = ctl_in(&gpio, Some(st.path().into()));
        c.apply(QnapSettings::default());
        c.set_bays(vec![disk(1, "sda", "", HealthVerdict::Failing)]);
        assert!(!c.status().alarm);
        assert_eq!(std::fs::read_to_string(st.path().join(MUTE_FILE)).unwrap(), "1:WD-1", "nothing said about the disk");
        // the mute file of an older version: taken over while the name still matches
        std::fs::write(st.path().join(MUTE_FILE), "1:sdb").unwrap();
        let (c, ..) = ctl_in(&gpio, Some(st.path().into()));
        c.apply(QnapSettings::default());
        c.set_bays(vec![disk(1, "sdb", "WD-1", HealthVerdict::Failing)]);
        assert!(!c.status().alarm);
        assert_eq!(std::fs::read_to_string(st.path().join(MUTE_FILE)).unwrap(), "1:WD-1");
    }

    #[test]
    fn the_confirmation_is_bound_to_the_machine() {
        let st = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        fake_hs251(d.path(), Some("f71869a"));
        // a model still untested: a verified one needs no confirmation
        let m = &ALL_LEDS;
        assert!(!mapping_confirmed_on(d.path(), st.path(), m));
        write_confirmation(d.path(), st.path(), m).unwrap();
        assert!(mapping_confirmed_on(d.path(), st.path(), m));
        // the disks moved to another machine of the same model
        std::fs::write(d.path().join("sys/class/net/eth0/address"), "00:08:9b:12:34:56\n").unwrap();
        assert!(!mapping_confirmed_on(d.path(), st.path(), m));
    }

    #[test]
    fn a_worker_runs_with_no_gpio_access_and_status_keeps_working() {
        let gpio = fake_gpio();
        let m = &MODELS[0];
        gpio.set_direction(&chip_label(m.reset_button), m.reset_button.offset, Direction::Input);
        gpio.set_direction(&chip_label(m.usb_copy_button), m.usb_copy_button.offset, Direction::Input);
        let (c, ..) = driving(&gpio, QnapSettings::default());
        let writes = gpio.writes().len();
        let after = c.pause_for_worker(|| {
            // during the worker: a status and a settings change, neither touches a line
            assert!(c.status().mapping_confirmed);
            c.apply(QnapSettings { led_control: true, status_led: StatusLed::Red, ..Default::default() });
            c.tick(Instant::now());
            gpio.writes().len()
        });
        assert_eq!(after, writes, "nothing written while the worker runs");
        assert_eq!(c.status().status_led, "red");
        assert_eq!(gpio.level("gpio-f7188x-6", 3), Some(false), "the pending change goes out afterwards");
    }

    #[test]
    fn no_verdict_is_not_a_recovery() {
        let gpio = fake_gpio();
        let (c, ..) = ctl(&gpio);
        c.apply(QnapSettings::default());
        c.set_bays(vec![bay(1, HealthVerdict::Failing)]);
        assert!(c.status().alarm);
        c.set_bays(vec![bay(1, HealthVerdict::Unknown)]);
        assert!(c.status().alarm, "an unreadable disk keeps its last verdict");
        assert_eq!(c.status().bays[0].led, "on");
    }

    #[test]
    fn turning_the_setting_off_stops_the_alarm() {
        let gpio = fake_gpio();
        let (c, ..) = ctl(&gpio);
        c.apply(QnapSettings::default());
        c.set_bays(vec![bay(1, HealthVerdict::Failing)]);
        assert!(c.status().alarm);
        c.apply(QnapSettings { beep_on_disk_failure: false, ..Default::default() });
        assert!(!c.status().alarm);
    }

    #[test]
    fn silenced_at_start_and_at_shutdown() {
        let gpio = fake_gpio();
        let (c, rec, _) = ctl(&gpio);
        assert_eq!(*rec.0.lock().unwrap(), vec![0], "a previous process may have left a tone on");
        c.shutdown();
        assert_eq!(*rec.0.lock().unwrap(), vec![0, 0]);
    }

    /// The worker keeps ticking while rynasd finishes stopping: an alarm due then stays
    /// silent, and a pattern under way ends before the speaker is silenced.
    #[test]
    fn no_tone_after_shutdown() {
        let gpio = fake_gpio();
        let (c, rec, _) = ctl(&gpio);
        c.beep_async(BeepKind::ThreeLong);
        for _ in 0..200 {
            if rec.0.lock().unwrap().contains(&800) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        c.shutdown();
        assert!(!c.beeping.load(Ordering::SeqCst), "the pattern ended first");
        assert_eq!(rec.0.lock().unwrap().last(), Some(&0));
        c.apply(QnapSettings::default());
        c.set_bays(vec![bay(1, HealthVerdict::Failing)]);
        assert!(c.status().alarm);
        rec.0.lock().unwrap().clear();
        c.tick(Instant::now());
        c.beep_async(BeepKind::Short);
        std::thread::sleep(Duration::from_millis(50));
        let sounds = rec.0.lock().unwrap().clone();
        assert!(sounds.is_empty(), "{sounds:?}");
    }

    #[test]
    fn honest_status_without_the_gpio_driver() {
        let d = tempfile::tempdir().unwrap();
        fake_hs251(d.path(), Some("f71869a"));
        let mut empty = MemoryGpio::new(Vec::new());
        let c = confirm(d.path(), &MODELS[0], &mut empty).unwrap();
        assert!(!c.gpio_loaded());
        let ctl = Controller::new(c, d.path(), Box::new(empty.clone()), Arc::new(Rec::default()), Box::new(|_| {}), None, None);
        ctl.confirm_mapping("HS-251").unwrap();
        ctl.apply(QnapSettings { led_control: true, ..Default::default() });
        assert_eq!(ctl.tick(Instant::now()), None, "no driver: nothing to poll, the worker sleeps");
        assert!(empty.writes().is_empty());
        let s = ctl.status();
        assert!(s.features.iter().any(|f| f.id == "status_led" && f.reason == "driver_missing"));
    }
}
