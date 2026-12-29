//! The scheduler tasks of rynas's own recurring jobs (S3 of `docs/research/scheduling.md`):
//! the "updates available" check, the Docker image check and automatic updates, the app
//! catalog refresh, the PC backup maintenance, and the deduplication windows. Before S3 most
//! of them were loops inside rynasd; now each is a task owned by its feature
//! (`rynas_api_types::scheduler::system`), so it goes through the scheduling gate, shows on
//! the Task Scheduler page with its history, and is paused with the others. The PC folders'
//! retention was one (hourly) until it moved to rynasd's own timer, armed at its next
//! deadline: its stored task is removed ([`RETIRED`]).
//!
//! - **Migration** ([`ensure`], at every start of rynasd): the tasks the features want are
//!   built from their applied settings (the same times, windows and intervals the loops had)
//!   and applied when the stored ones differ: the first start after the upgrade creates
//!   them, later starts find nothing to do. What a user changed on the Task Scheduler page
//!   (notifications, priority, timeout, retry; whether a task the feature does not switch is
//!   on) is kept.
//! - **Changes**: a feature that changes its schedule stages its tasks with its settings
//!   ([`stage_docker`]) or applies them with its settings ([`apply_pc`]).

use rynas_api_types::dedup::{DEDUP_KEY, DedupConfig};
use rynas_api_types::docker::DockerSettings;
use rynas_api_types::scheduler::scrub;
use rynas_api_types::scheduler::system::{self, keep_options};
use rynas_api_types::scheduler::{ScheduledTask, SchedulerConfig, TaskAction};
use rynas_api_types::updates::{AutoUpdates, KernelPolicy};
use rynas_config::Config;
use rynas_scheduler::SCHEDULER_KEY;
use rynas_scheduler::domain::normalize_task;

use crate::ops::Res;
use crate::services::{docs, stage};

/// What the features' settings say about their tasks.
#[derive(Debug, Clone, Default)]
pub struct Wanted {
    /// The Docker settings (`None`: Docker's tasks are not touched).
    pub docker: Option<DockerSettings>,
    /// The PC backups' maintenance hour (`None`: no file-method PC backups in this rynasd).
    pub pc_hour: Option<u8>,
    /// The deduplication settings (`None`: not touched).
    pub dedup: Option<DedupConfig>,
    /// The updates check.
    pub always: bool,
    /// The automatic system updates' window and the kernel policy (`None`: not touched).
    pub kernel: Option<(AutoUpdates, KernelPolicy)>,
}

/// The tasks to store, each with whether its feature decides when it is on.
pub fn tasks(w: &Wanted) -> Vec<(ScheduledTask, bool)> {
    let mut out = Vec::new();
    if w.always {
        out.push((system::updates_check(), false));
    }
    if let Some((a, k)) = &w.kernel {
        out.push((system::kernel_update(a, k), true));
    }
    if let Some(d) = &w.docker {
        out.push((system::docker_image_check(), false));
        out.push((system::docker_auto_update(&d.auto_update), true));
        out.push((system::apps_catalog(d.apps_online_catalog), true));
    }
    if let Some(h) = w.pc_hour {
        out.push((system::pc_maintenance(h), false));
    }
    if let Some(dd) = &w.dedup {
        for (key, s) in &dd.jobs {
            out.push((crate::dedup::job_task(key, s), true));
        }
    }
    out
}

/// Jobs of rynas that left the Task Scheduler: their stored tasks are removed. The PC folders'
/// retention runs on rynasd's own timer, armed at the next deadline
/// ([`crate::pc_backup::spawn_retention_timer`]), instead of every hour.
const RETIRED: &[&str] = &[system::PC_RETENTION];

/// Puts the wanted tasks into `doc`; `true` when something changed. A task the user made
/// earlier with the id of one of rynas's jobs (another action) is renamed (`<id>-user`,
/// schedule and everything else kept) and the job takes its id. A deduplication task is only
/// rewritten when it exists (its settings create it). The tasks of [`RETIRED`] jobs go.
pub fn merge(doc: &mut SchedulerConfig, wanted: Vec<(ScheduledTask, bool)>, log: &dyn Fn(&str)) -> bool {
    let mut changed = false;
    let retired = |t: &ScheduledTask| RETIRED.contains(&t.id.as_str()) && t.action == system_action(&t.id);
    for t in doc.tasks.iter().filter(|t| retired(t)) {
        log(&format!("task {}: removed (rynasd runs this job on its own timer now)", t.id));
        changed = true;
    }
    doc.tasks.retain(|t| !retired(t));
    // the users' tasks on the ids of rynas's jobs move aside
    // (the automatic system updates are never stored: a task with their id is always a user's)
    let clash = |t: &ScheduledTask| system::RESERVED.contains(&t.id.as_str()) && t.action != system_action(&t.id);
    let taken: Vec<usize> = doc.tasks.iter().enumerate().filter(|(_, t)| clash(t)).map(|(i, _)| i).collect();
    for i in taken {
        let old = doc.tasks[i].id.clone();
        let new = (1..)
            .map(|n| if n == 1 { format!("{old}-user") } else { format!("{old}-user-{n}") })
            .find(|id| !doc.tasks.iter().any(|t| t.id == *id))
            .unwrap_or_default();
        let msg = format!("task {old} has the id of a job of rynas: renamed {new} (its schedule is kept)");
        tracing::warn!("scheduler: {msg}");
        log(&msg);
        doc.tasks[i].id = new;
        changed = true;
    }
    for (want, feature_enables) in wanted {
        let pos = doc.tasks.iter().position(|t| t.id == want.id);
        let cur = pos.map(|i| doc.tasks[i].clone());
        if cur.is_none() && matches!(want.action, TaskAction::Dedup { .. }) {
            continue;
        }
        let new = keep_options(want, cur.as_ref(), feature_enables);
        let new = match normalize_task(new) {
            Ok(t) => t,
            Err(e) => {
                log(&format!("task: {e}"));
                continue;
            }
        };
        let same = cur.as_ref().is_some_and(|c| {
            let mut c = c.clone();
            c.migrate();
            normalize_task(c).is_ok_and(|c| c == new)
        });
        if same {
            continue;
        }
        log(&format!("task {}: {}", new.id, if cur.is_some() { "brought to its feature's settings" } else { "created" }));
        match pos {
            Some(i) => doc.tasks[i] = new,
            None => doc.tasks.push(new),
        }
        changed = true;
    }
    changed
}

/// The action of the job of rynas with id `id` (none: a placeholder that matches nothing).
fn system_action(id: &str) -> TaskAction {
    match id {
        system::UPDATES_CHECK => TaskAction::UpdatesCheck,
        system::DOCKER_IMAGE_CHECK => TaskAction::DockerImageCheck,
        system::DOCKER_AUTO_UPDATE => TaskAction::DockerAutoUpdate,
        system::KERNEL_UPDATE => TaskAction::KernelUpdate,
        system::APPS_CATALOG => TaskAction::AppsCatalog,
        system::PC_MAINTENANCE => TaskAction::PcMaintenance,
        system::PC_RETENTION => TaskAction::PcRetention,
        _ => TaskAction::SystemUpgrade,
    }
}

/// The window of the automatic system updates and the kernel policy: applied, or as `owner`
/// staged them (`None` when this rynasd has no updates keys).
pub fn kernel_wanted(cfg: &Config, owner: Option<&str>) -> Result<Option<(AutoUpdates, KernelPolicy)>, String> {
    let keys = cfg.keys();
    if !keys.iter().any(|k| k == rynas_updates::AUTO_KEY) || !keys.iter().any(|k| k == rynas_updates::KERNEL_KEY) {
        return Ok(None);
    }
    let value = |key: &str| -> Result<Option<serde_json::Value>, String> {
        if let Some(o) = owner
            && let Some(p) = cfg.pending_value(o, key).map_err(|e| e.to_string())?
        {
            return Ok(p);
        }
        cfg.current(key).map_err(|e| e.to_string())
    };
    let a: AutoUpdates = match value(rynas_updates::AUTO_KEY)? {
        Some(v) => serde_json::from_value(v).map_err(|e| e.to_string())?,
        None => AutoUpdates::default(),
    };
    let k: KernelPolicy = match value(rynas_updates::KERNEL_KEY)? {
        Some(v) => serde_json::from_value(v).map_err(|e| e.to_string())?,
        None => KernelPolicy::default(),
    };
    Ok(Some((a, k)))
}

/// `updates.auto` or `updates.kernel` staged by `owner`: the kernel task is staged with them
/// (they go live together).
pub fn stage_kernel(cfg: &Config, owner: &str, key: &str) -> Res<()> {
    if !cfg.keys().iter().any(|k| k == SCHEDULER_KEY) {
        return Ok(());
    }
    let Some(kernel) = kernel_wanted(cfg, Some(owner)).map_err(crate::ops::Error::internal)? else {
        return Ok(());
    };
    let (mut sched, _, _): (SchedulerConfig, SchedulerConfig, _) = docs(cfg, owner, SCHEDULER_KEY)?;
    if merge(&mut sched, tasks(&Wanted { kernel: Some(kernel), ..Default::default() }), &|l| tracing::debug!("scheduler: {l}")) {
        stage(cfg, owner, SCHEDULER_KEY, &sched)?;
        cfg.stage_group(owner, &[key, SCHEDULER_KEY], false)?;
    }
    Ok(())
}

/// At the start of rynasd: the tasks of the jobs, applied when they differ from the stored
/// ones (the first start after the upgrade creates them). `Ok(None)`: nothing to change.
pub fn ensure(cfg: &Config, pc_hour: Option<u8>, log: &dyn Fn(&str)) -> Result<Option<u64>, String> {
    let applied = |key: &str| cfg.applied(key).map_err(|e| e.to_string());
    let docker: DockerSettings = match applied(crate::docker::DOCKER_KEY)? {
        Some(v) => serde_json::from_value(v).map_err(|e| e.to_string())?,
        None => DockerSettings::default(),
    };
    let dedup: Option<DedupConfig> = applied(DEDUP_KEY)?.and_then(|v| serde_json::from_value(v).ok());
    let kernel = kernel_wanted(cfg, None)?;
    let wanted = tasks(&Wanted { docker: Some(docker), pc_hour, dedup, always: true, kernel });
    cfg.apply_update("rynas", SCHEDULER_KEY, "scheduled tasks of rynas's own jobs", log, |cur| {
        let mut doc: SchedulerConfig = match cur {
            Some(v) => serde_json::from_value(v).map_err(|e| e.to_string())?,
            None => SchedulerConfig::default(),
        };
        if !merge(&mut doc, wanted, log) {
            return Ok(None);
        }
        serde_json::to_value(doc).map(Some).map_err(|e| e.to_string())
    })
    .map_err(|e| e.to_string())
}

/// Docker settings staged by `owner`: their tasks are staged with them (both go live
/// together).
pub fn stage_docker(cfg: &Config, owner: &str, d: &DockerSettings) -> Res<()> {
    // a rynasd without the Task Scheduler (some test setups): nothing to stage
    if !cfg.keys().iter().any(|k| k == SCHEDULER_KEY) {
        return Ok(());
    }
    let (mut sched, _, _): (SchedulerConfig, SchedulerConfig, _) = docs(cfg, owner, SCHEDULER_KEY)?;
    let wanted = tasks(&Wanted { docker: Some(d.clone()), ..Default::default() });
    if merge(&mut sched, wanted, &|l| tracing::debug!("scheduler: {l}")) {
        stage(cfg, owner, SCHEDULER_KEY, &sched)?;
        cfg.stage_group(owner, &[crate::docker::DOCKER_KEY, SCHEDULER_KEY], false)?;
    }
    Ok(())
}

/// The PC backups' maintenance hour changed (their settings apply at once): its task is
/// applied at once too.
pub fn apply_pc(cfg: &Config, who: &str, hour: u8) -> Result<Option<u64>, String> {
    if !cfg.keys().iter().any(|k| k == SCHEDULER_KEY) {
        return Ok(None);
    }
    let wanted = tasks(&Wanted { pc_hour: Some(hour), ..Default::default() });
    cfg.apply_update(who, SCHEDULER_KEY, "PC backup maintenance hour", &|l| tracing::info!("scheduler: {l}"), |cur| {
        let mut doc: SchedulerConfig = match cur {
            Some(v) => serde_json::from_value(v).map_err(|e| e.to_string())?,
            None => SchedulerConfig::default(),
        };
        if !merge(&mut doc, wanted, &|l| tracing::info!("scheduler: {l}")) {
            return Ok(None);
        }
        serde_json::to_value(doc).map(Some).map_err(|e| e.to_string())
    })
    .map_err(|e| e.to_string())
}

/// The monthly scrub of a volume just created (`mountpoint`), applied at once; nothing when a
/// task scrubs it already. `Ok(true)`: a task was added.
pub fn add_scrub(cfg: &Config, who: &str, label: &str, mountpoint: &str, log: &dyn Fn(&str)) -> Result<bool, String> {
    if !cfg.keys().iter().any(|k| k == SCHEDULER_KEY) {
        return Ok(false);
    }
    let comment = format!("monthly data scrub of volume {label}");
    cfg.apply_update(who, SCHEDULER_KEY, &comment, log, |cur| {
        let mut doc: SchedulerConfig = match cur {
            Some(v) => serde_json::from_value(v).map_err(|e| e.to_string())?,
            None => SchedulerConfig::default(),
        };
        if doc.tasks.iter().any(|t| scrub::covers(t, &[mountpoint.to_string()])) {
            return Ok(None);
        }
        let t = normalize_task(scrub::monthly(label, &format!("Data scrub of {label}"), mountpoint, &doc.tasks))?;
        doc.tasks.push(t);
        serde_json::to_value(doc).map(Some).map_err(|e| e.to_string())
    })
    .map(|rev| rev.is_some())
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::scheduler::NotifyPolicy;

    #[test]
    fn merge_creates_keeps_and_leaves_alone() {
        let mut doc = SchedulerConfig::default();
        let w = Wanted { docker: Some(DockerSettings::default()), pc_hour: Some(3), always: true, ..Default::default() };
        assert!(merge(&mut doc, tasks(&w), &|_| {}));
        let ids: Vec<&str> = doc.tasks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["updates-check", "docker-update-check", "docker-auto-update", "apps-catalog-refresh", "pc-maintenance"]);
        // a second pass changes nothing (no apply at every start)
        assert!(!merge(&mut doc, tasks(&w), &|_| {}));
        // the user's options stay; a new hour moves the task
        doc.tasks[0].notify = NotifyPolicy::Always;
        doc.tasks[0].enabled = false;
        let w2 = Wanted { pc_hour: Some(5), always: true, ..Default::default() };
        assert!(merge(&mut doc, tasks(&w2), &|_| {}));
        assert_eq!(doc.tasks[0].notify, NotifyPolicy::Always);
        assert!(!doc.tasks[0].enabled);
        let m = doc.tasks.iter().find(|t| t.id == "pc-maintenance").unwrap();
        assert_eq!(m.trigger.on_calendar().as_deref(), Some("*-*-* 05:00:00"));
        // a user task made earlier with the id of a job moves aside, its schedule kept; one on
        // the id of the automatic system updates too
        let mut user = doc.tasks[0].clone();
        user.action = TaskAction::Command { command: "true".into(), user: "root".into() };
        user.owner = Default::default();
        user.trigger = rynas_api_types::scheduler::TaskTrigger::Calendar {
            on_calendar: "*-*-* 05:00:00".into(),
            cron: None,
            persistent: true,
            randomized_delay_s: 0,
        };
        let mut apt = user.clone();
        apt.id = "apt-upgrade".into();
        let mut mine = SchedulerConfig { tasks: vec![user.clone(), apt] };
        assert!(merge(&mut mine, tasks(&Wanted { always: true, ..Default::default() }), &|_| {}));
        let ids: Vec<&str> = mine.tasks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["updates-check-user", "apt-upgrade-user", "updates-check"]);
        assert_eq!(mine.tasks[0].trigger, user.trigger);
        assert_eq!(mine.tasks[2].action, TaskAction::UpdatesCheck);
        assert!(!merge(&mut mine, tasks(&Wanted { always: true, ..Default::default() }), &|_| {}));
    }

    /// The hourly retention task an older rynas stored goes (rynasd's own timer runs the
    /// retention now); a user's task on its id is only moved aside, never removed.
    #[test]
    fn the_retired_retention_task_is_removed() {
        let mut doc = SchedulerConfig { tasks: vec![system::updates_check(), system::pc_retention()] };
        let lines = std::cell::RefCell::new(Vec::<String>::new());
        assert!(merge(&mut doc, tasks(&Wanted { always: true, ..Default::default() }), &|l| lines.borrow_mut().push(l.to_string())));
        assert_eq!(doc.tasks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["updates-check"]);
        let lines = lines.into_inner();
        assert!(lines.iter().any(|l| l.contains("pcbackup-retention: removed")), "{lines:?}");
        assert!(!merge(&mut doc, tasks(&Wanted { always: true, ..Default::default() }), &|_| {}));
        let mut user = system::pc_retention();
        user.action = TaskAction::Command { command: "true".into(), user: "root".into() };
        let mut doc = SchedulerConfig { tasks: vec![user] };
        assert!(merge(&mut doc, tasks(&Wanted::default()), &|_| {}));
        assert_eq!(doc.tasks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["pcbackup-retention-user"]);
    }

    #[test]
    fn deduplication_tasks_move_to_their_window() {
        let mut dd = DedupConfig::default();
        dd.jobs.insert("vol1".into(), serde_json::from_str("{}").unwrap());
        // as 0.8.15 stored it: one calendar expression
        let old: ScheduledTask = serde_json::from_str(
            r#"{"id":"dedup-vol1","name":"Deduplication vol1","description":"","enabled":true,"action":{"kind":"dedup","volume":"vol1"},"trigger":{"kind":"calendar","on_calendar":"*-*-* 01:00:00","persistent":false,"randomized_delay_s":0},"notify":"never"}"#,
        )
        .unwrap();
        let mut doc = SchedulerConfig { tasks: vec![old] };
        assert!(merge(&mut doc, tasks(&Wanted { dedup: Some(dd.clone()), ..Default::default() }), &|_| {}));
        assert!(matches!(&doc.tasks[0].trigger, rynas_api_types::scheduler::TaskTrigger::Window { stop_at_end: true, .. }));
        assert!(!doc.tasks[0].effective_policy().missed.catches_up());
        // a job without a task (off and never saved) gets none
        let mut empty = SchedulerConfig::default();
        assert!(!merge(&mut empty, tasks(&Wanted { dedup: Some(dd), ..Default::default() }), &|_| {}));
    }

    /// The first start after the upgrade applies the tasks (units written, timers started);
    /// the next start finds nothing to do.
    #[test]
    fn ensure_applies_once() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let sys = Arc::new(rynas_config::MemorySystem::new("nas"));
        let cfg = Config::open(
            rynas_config::ConfigOptions::new(dir.path().join("state"), &root),
            sys.clone(),
            vec![Arc::new(rynas_scheduler::SchedulerDomain::new(
                rynas_scheduler::units::Paths::default(),
                Arc::new(|_: &str| None),
            ))],
        )
        .unwrap();
        assert!(ensure(&cfg, Some(3), &|_| {}).unwrap().is_some());
        let doc: SchedulerConfig = serde_json::from_value(cfg.applied(SCHEDULER_KEY).unwrap().unwrap()).unwrap();
        assert_eq!(doc.tasks.len(), 5);
        let timer = std::fs::read_to_string(root.join("etc/systemd/system/rynas-task-pc-maintenance.timer")).unwrap();
        assert!(timer.contains("OnCalendar=*-*-* 03:00:00\nPersistent=true\n"), "{timer}");
        assert!(sys.state().calls.iter().any(|c| c.contains("rynas-task-updates-check.timer")));
        assert_eq!(ensure(&cfg, Some(3), &|_| {}).unwrap(), None);
        // a new volume gets its scrub once, on a night of its own
        assert!(add_scrub(&cfg, "admin", "vol1", "/vol1", &|_| {}).unwrap());
        assert!(!add_scrub(&cfg, "admin", "vol1", "/vol1", &|_| {}).unwrap());
        assert!(add_scrub(&cfg, "admin", "vol2", "/vol2", &|_| {}).unwrap());
        let timer = |id: &str| std::fs::read_to_string(root.join(format!("etc/systemd/system/rynas-task-{id}.timer"))).unwrap();
        assert!(timer("scrub-vol1").contains("OnCalendar=Sun *-*-08..14 02:00:00\nPersistent=true\n"), "{}", timer("scrub-vol1"));
        assert!(timer("scrub-vol2").contains("OnCalendar=Sun *-*-15..21 02:00:00\n"), "{}", timer("scrub-vol2"));
        // a new maintenance hour, at once
        assert!(apply_pc(&cfg, "admin", 4).unwrap().is_some());
        let timer = std::fs::read_to_string(root.join("etc/systemd/system/rynas-task-pc-maintenance.timer")).unwrap();
        assert!(timer.contains("OnCalendar=*-*-* 04:00:00\n"), "{timer}");
    }
}
