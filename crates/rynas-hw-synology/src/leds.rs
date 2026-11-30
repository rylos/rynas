//! Bay identify: the disk LEDs are LED class devices (`/sys/class/leds/syno:green:diskN`,
//! `syno:orange:diskN`, drivers leds-synology-lp3943 / leds-atmega1608), not microcontroller
//! commands. synohwd's LED loop rewrites a bay only when the state it wants changes, so rynas
//! can borrow the LEDs of a bay: green off, orange blinking (kernel `timer` trigger, else a
//! software blink), then restore exactly the triggers and brightness it found, also when rynasd
//! stops in the middle of a blink ([`Identifier::restore_all`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rynas_hw::ControlError;

pub const LEDS: &str = "/sys/class/leds";
/// Blink half-period.
const BLINK_MS: u64 = 250;

/// Current trigger and the available ones from a `trigger` attribute (`none [ata1] timer`).
/// A file without brackets (a fake sysfs in tests) is its own current value.
pub fn parse_trigger(text: &str) -> (String, Vec<String>) {
    let mut current = None;
    let mut all = Vec::new();
    for w in text.split_whitespace() {
        if let Some(inner) = w.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
            current = Some(inner.to_string());
            all.push(inner.to_string());
        } else {
            all.push(w.to_string());
        }
    }
    let current = current.unwrap_or_else(|| {
        if all.len() == 1 {
            all[0].clone()
        } else {
            "none".into()
        }
    });
    (current, all)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Saved {
    trigger: String,
    brightness: String,
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn write(p: &Path, v: &str) -> Result<(), String> {
    std::fs::write(p, v).map_err(|e| format!("{}: {e}", p.display()))
}

fn save(led: &Path) -> Saved {
    Saved {
        trigger: parse_trigger(&read(&led.join("trigger"))).0,
        brightness: read(&led.join("brightness")),
    }
}

/// Puts a LED back: the trigger first (writing 0 to `brightness` would detach it), then the
/// brightness when it is fixed or non-zero (a non-zero value keeps the trigger: synohwd's dimming).
fn restore(led: &Path, s: &Saved) {
    let _ = write(&led.join("trigger"), &s.trigger);
    let fixed = s.trigger == "none";
    let lit = s.brightness.parse::<u32>().is_ok_and(|b| b > 0);
    if fixed || lit {
        let _ = write(&led.join("brightness"), &s.brightness);
    }
}

/// A blinking bay: its deadline and the LED states it gives back.
struct Active {
    deadline: Instant,
    green: Option<Saved>,
    orange: Option<Saved>,
}

/// Blinking bays, their deadlines and what their LEDs showed before (at most one entry per
/// bay: M1). The saved states live here, not in the blink thread, so that whoever ends a blink
/// (its thread, a failed start, rynasd stopping: [`Identifier::restore_all`]) can give the
/// LEDs back: synohwd would not, it rewrites a bay only when its own state for it changes.
#[derive(Clone, Default)]
pub struct Identifier {
    root: PathBuf,
    active: Arc<Mutex<HashMap<u32, Active>>>,
}

impl Identifier {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            active: Arc::default(),
        }
    }

    fn led(&self, color: &str, bay: u32) -> PathBuf {
        rynas_hw::under(&self.root, &format!("{LEDS}/syno:{color}:disk{bay}"))
    }

    /// The bays blinking now.
    pub fn blinking(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self.active.lock().unwrap().keys().copied().collect();
        v.sort();
        v
    }

    /// Blinks bay `bay` for `duration` and restores it; returns at once. A second call
    /// while it blinks moves the deadline.
    pub fn identify(&self, bay: u32, duration: Duration) -> Result<(), ControlError> {
        let (green, orange) = (self.led("green", bay), self.led("orange", bay));
        if !orange.is_dir() && !green.is_dir() {
            return Err(ControlError::NotFound(format!("bay {bay} has no LED")));
        }
        let deadline = Instant::now() + duration;
        // the LEDs change under the lock: restore_all never runs between the save and the
        // change, which would leave a bay blinking after it
        let mut a = self.active.lock().unwrap();
        if let Some(e) = a.get_mut(&bay) {
            e.deadline = deadline;
            return Ok(());
        }
        a.insert(
            bay,
            Active {
                deadline,
                green: green.is_dir().then(|| save(&green)),
                orange: orange.is_dir().then(|| save(&orange)),
            },
        );
        // the LED that blinks: orange if the bay has one
        let blink = if orange.is_dir() { orange.clone() } else { green.clone() };
        if orange.is_dir() && green.is_dir() {
            let _ = write(&green.join("trigger"), "none");
            let _ = write(&green.join("brightness"), "0");
        }
        let (_, triggers) = parse_trigger(&read(&blink.join("trigger")));
        let hw_timer = triggers.iter().any(|t| t == "timer");
        let started = if hw_timer {
            write(&blink.join("trigger"), "timer")
                .and_then(|_| write(&blink.join("delay_on"), &BLINK_MS.to_string()))
                .and_then(|_| write(&blink.join("delay_off"), &BLINK_MS.to_string()))
        } else {
            write(&blink.join("trigger"), "none")
                .and_then(|_| write(&blink.join("brightness"), "255"))
        };
        if let Err(e) = started {
            self.give_back(&mut a, bay);
            return Err(ControlError::Failed(e));
        }
        drop(a);
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("identify-bay{bay}"))
            .stack_size(64 << 10)
            .spawn(move || me.blink_until_due(bay, &blink, hw_timer));
        spawned.map(|_| ()).map_err(|e| {
            // the thread never ran: nothing else would put the LEDs back
            self.give_back(&mut self.active.lock().unwrap(), bay);
            ControlError::Failed(format!("identify thread: {e}"))
        })
    }

    /// The blink thread: software blink when there is no `timer` trigger, the LEDs given back
    /// at the deadline (which a second identify may move). It ends without touching anything
    /// when the bay was already given back ([`Identifier::restore_all`]).
    fn blink_until_due(&self, bay: u32, blink: &Path, hw_timer: bool) {
        let mut on = true;
        loop {
            let due = {
                let mut a = self.active.lock().unwrap();
                let Some(due) = a.get(&bay).map(|e| e.deadline) else { return };
                if Instant::now() >= due {
                    self.give_back(&mut a, bay);
                    return;
                }
                due
            };
            std::thread::sleep(Duration::from_millis(BLINK_MS).min(due.saturating_duration_since(Instant::now())));
            if !hw_timer {
                // under the lock and only while the bay is still ours: a toggle after
                // restore_all would undo the brightness it put back
                let a = self.active.lock().unwrap();
                if !a.contains_key(&bay) {
                    return;
                }
                on = !on;
                let _ = write(&blink.join("brightness"), if on { "255" } else { "0" });
            }
        }
    }

    /// Takes `bay` out of the blinking ones and puts its LEDs back as they were found.
    fn give_back(&self, active: &mut HashMap<u32, Active>, bay: u32) {
        if let Some(e) = active.remove(&bay) {
            self.restore_bay(bay, &e);
        }
    }

    fn restore_bay(&self, bay: u32, e: &Active) {
        let (green, orange) = (self.led("green", bay), self.led("orange", bay));
        if let (Some(s), true) = (&e.orange, orange.is_dir()) {
            restore(&orange, s);
        }
        if let (Some(s), true) = (&e.green, green.is_dir()) {
            restore(&green, s);
        }
    }

    /// Puts the LEDs of every blinking bay back at once (rynasd stopping, through
    /// `Module::stop`): a blink thread that dies with the process restores nothing.
    pub fn restore_all(&self) {
        let mut a = self.active.lock().unwrap_or_else(|e| e.into_inner());
        for (bay, e) in a.drain() {
            self.restore_bay(bay, &e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn led(root: &Path, color: &str, bay: u32, trigger: &str, brightness: &str) -> PathBuf {
        let d = root.join(format!("sys/class/leds/syno:{color}:disk{bay}"));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("trigger"), trigger).unwrap();
        std::fs::write(d.join("brightness"), brightness).unwrap();
        d
    }

    #[test]
    fn triggers() {
        assert_eq!(
            parse_trigger("none [ata3] timer heartbeat\n"),
            (
                "ata3".into(),
                vec![
                    "none".into(),
                    "ata3".into(),
                    "timer".into(),
                    "heartbeat".into()
                ]
            )
        );
        assert_eq!(parse_trigger("[none] timer").0, "none");
        assert_eq!(parse_trigger("timer").0, "timer");
        assert_eq!(parse_trigger("").0, "none");
    }

    fn wait_idle(id: &Identifier) {
        for _ in 0..100 {
            if id.blinking().is_empty() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("identify did not finish");
    }

    #[test]
    fn blink_and_restore_with_the_timer_trigger() {
        let d = tempfile::tempdir().unwrap();
        let g = led(d.path(), "green", 2, "none [ata2] timer", "255");
        let o = led(d.path(), "orange", 2, "[none] timer", "0");
        let id = Identifier::new(d.path());
        id.identify(2, Duration::from_millis(300)).unwrap();
        assert_eq!(id.blinking(), vec![2]);
        assert_eq!(read(&o.join("trigger")), "timer");
        assert_eq!(read(&o.join("delay_on")), "250");
        assert_eq!(read(&g.join("brightness")), "0");
        // a second call extends, never stacks
        id.identify(2, Duration::from_millis(300)).unwrap();
        wait_idle(&id);
        assert_eq!(read(&g.join("trigger")), "ata2");
        assert_eq!(read(&g.join("brightness")), "255");
        assert_eq!(read(&o.join("trigger")), "none");
        assert_eq!(read(&o.join("brightness")), "0");
    }

    #[test]
    fn software_blink_without_timer() {
        let d = tempfile::tempdir().unwrap();
        let g = led(d.path(), "green", 1, "[none]", "64");
        let o = led(d.path(), "orange", 1, "[none]", "0");
        let id = Identifier::new(d.path());
        id.identify(1, Duration::from_millis(200)).unwrap();
        wait_idle(&id);
        // dimmed fixed green comes back dimmed
        assert_eq!(read(&g.join("brightness")), "64");
        assert_eq!(read(&o.join("brightness")), "0");
        assert_eq!(read(&o.join("trigger")), "none");
    }

    /// rynasd stopping in the middle of a blink: the LEDs come back at once, and the blink
    /// thread, still running, never touches them again.
    #[test]
    fn restore_all_gives_the_leds_back_before_the_deadline() {
        let d = tempfile::tempdir().unwrap();
        let g = led(d.path(), "green", 1, "none [ata1] timer", "255");
        let o = led(d.path(), "orange", 1, "[none]", "0");
        let g2 = led(d.path(), "green", 2, "[none]", "64");
        let o2 = led(d.path(), "orange", 2, "[none] timer", "0");
        let id = Identifier::new(d.path());
        id.identify(1, Duration::from_secs(30)).unwrap();
        id.identify(2, Duration::from_secs(30)).unwrap();
        assert_eq!(id.blinking(), vec![1, 2]);
        assert_eq!(read(&o2.join("trigger")), "timer");
        id.restore_all();
        assert!(id.blinking().is_empty());
        let check = || {
            assert_eq!(read(&g.join("trigger")), "ata1");
            assert_eq!(read(&g.join("brightness")), "255");
            assert_eq!(read(&o.join("trigger")), "none");
            assert_eq!(read(&o.join("brightness")), "0");
            assert_eq!(read(&g2.join("brightness")), "64");
            assert_eq!(read(&o2.join("trigger")), "none");
            assert_eq!(read(&o2.join("brightness")), "0");
        };
        check();
        // bay 1 blinked in software: its thread wakes up and finds the bay given back
        std::thread::sleep(Duration::from_millis(3 * BLINK_MS));
        check();
        // and a new identify starts from the restored state
        id.identify(1, Duration::from_millis(100)).unwrap();
        wait_idle(&id);
        check();
    }

    #[test]
    fn unknown_bay() {
        let d = tempfile::tempdir().unwrap();
        let id = Identifier::new(d.path());
        assert!(matches!(
            id.identify(9, Duration::from_secs(1)),
            Err(ControlError::NotFound(_))
        ));
        assert!(id.blinking().is_empty());
    }
}
