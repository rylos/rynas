//! A `docker run` command line turned into a compose file (the stack editor's "Import a
//! docker run command"). Pure text work: nothing runs, no shell is involved. Every option this
//! does not convert is listed in [`Converted::ignored`], never dropped silently.

/// The result of [`convert`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Converted {
    /// `compose.yaml` text with one service.
    pub compose: String,
    /// A stack name suggestion (`--name`, else the image's name), already a valid name.
    pub name: String,
    /// Options left out (as written on the command line).
    pub ignored: Vec<String>,
}

/// A YAML node of the emitted file (keys keep their order).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Str(String),
    Bool(bool),
    List(Vec<Node>),
    Map(Vec<(String, Node)>),
}

/// Splits a command line like a POSIX shell would for words: single and double quotes,
/// backslash escapes, backslash-newline continuations. No expansion of any kind: a `$` the
/// shell would expand stays (compose reads the variable from the stack's `.env`), a literal
/// one (single quotes, escaped) comes out as `$$`, the way a compose file writes it.
pub fn split_words(cmd: &str) -> Result<Vec<String>, String> {
    const LITERAL_DOLLAR: &str = "$$";
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('\n') => {}
                Some('\r') => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                }
                Some('$') => {
                    cur.push_str(LITERAL_DOLLAR);
                    in_word = true;
                }
                Some(x) => {
                    cur.push(x);
                    in_word = true;
                }
                None => {}
            },
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some('$') => cur.push_str(LITERAL_DOLLAR),
                        Some(x) => cur.push(x),
                        None => return Err("a single quote is not closed".into()),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some('$') => cur.push_str(LITERAL_DOLLAR),
                            Some(x @ ('"' | '\\' | '`')) => cur.push(x),
                            Some('\n') => {}
                            Some(x) => {
                                cur.push('\\');
                                cur.push(x);
                            }
                            None => return Err("a double quote is not closed".into()),
                        },
                        Some(x) => cur.push(x),
                        None => return Err("a double quote is not closed".into()),
                    }
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

/// The switches of `docker run` (long names): every other option takes a value, so an option
/// this module does not know still leaves the image where it is.
const SWITCHES: &[&str] = &[
    "detach", "interactive", "tty", "rm", "privileged", "init", "read-only", "publish-all",
    "oom-kill-disable", "no-healthcheck", "sig-proxy", "help", "quiet", "disable-content-trust",
    "use-api-socket",
];

fn long_of(short: char) -> Option<&'static str> {
    Some(match short {
        'd' => "detach",
        'i' => "interactive",
        't' => "tty",
        'P' => "publish-all",
        'p' => "publish",
        'v' => "volume",
        'e' => "env",
        'h' => "hostname",
        'u' => "user",
        'w' => "workdir",
        'l' => "label",
        'm' => "memory",
        'a' => "attach",
        _ => return None,
    })
}

/// A valid stack name from free text: lower case, `a-z 0-9 - _`, starting with a letter or
/// digit, at most 63 characters; `app` when nothing is left.
fn stack_name(s: &str) -> String {
    let mut out: String = s
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    out = out.trim_start_matches(['-', '_']).to_string();
    out.truncate(63);
    let out = out.trim_end_matches(['-', '_']).to_string();
    if out.is_empty() { "app".into() } else { out }
}

/// The name part of an image reference (`ghcr.io/org/app:1.2@sha256:…` → `app`).
fn image_name(image: &str) -> &str {
    let no_digest = image.split('@').next().unwrap_or(image);
    let last = no_digest.rsplit('/').next().unwrap_or(no_digest);
    last.split(':').next().unwrap_or(last)
}

/// Converts `docker run …` (the leading `sudo`, `docker`, `run`/`container run` are optional).
pub fn convert(cmd: &str) -> Result<Converted, String> {
    let mut words = split_words(cmd)?;
    // drop the command itself
    let mut start = 0;
    for w in ["sudo", "docker", "podman"] {
        if words.get(start).map(String::as_str) == Some(w) {
            start += 1;
        }
    }
    if words.get(start).map(String::as_str) == Some("container") {
        start += 1;
    }
    if matches!(words.get(start).map(String::as_str), Some("run" | "create")) {
        start += 1;
    }
    words.drain(..start);

    let mut svc: Vec<(String, Node)> = Vec::new();
    let mut lists: Vec<(&'static str, Vec<Node>)> = Vec::new();
    let mut ignored: Vec<String> = Vec::new();
    let mut logging: Vec<(String, Node)> = Vec::new();
    let mut log_opts: Vec<(String, Node)> = Vec::new();
    let mut health: Vec<(String, Node)> = Vec::new();
    let mut networks: Vec<String> = Vec::new();
    let mut gpus: Option<(String, Node)> = None;
    let mut volumes: Vec<String> = Vec::new();
    let mut name: Option<String> = None;
    let mut image: Option<String> = None;
    let mut command: Vec<String> = Vec::new();

    fn push(lists: &mut Vec<(&'static str, Vec<Node>)>, key: &'static str, v: Node) {
        match lists.iter_mut().find(|(k, _)| *k == key) {
            Some((_, l)) => l.push(v),
            None => lists.push((key, vec![v])),
        }
    }
    let set = |svc: &mut Vec<(String, Node)>, k: &str, v: Node| {
        svc.retain(|(x, _)| x != k);
        svc.push((k.to_string(), v));
    };

    let mut i = 0;
    while i < words.len() {
        let w = words[i].clone();
        i += 1;
        if image.is_some() {
            command.push(w);
            continue;
        }
        if w == "--" {
            continue;
        }
        if !w.starts_with('-') || w == "-" {
            image = Some(w);
            continue;
        }
        // (long name, inline value, original text) of each option in this word
        let mut opts: Vec<(String, Option<String>, String)> = Vec::new();
        if let Some(long) = w.strip_prefix("--") {
            match long.split_once('=') {
                Some((k, v)) => opts.push((k.to_string(), Some(v.to_string()), w.clone())),
                None => opts.push((long.to_string(), None, w.clone())),
            }
        } else {
            // short options, possibly grouped (`-dit`) or with the value attached (`-p80:80`)
            let s: Vec<char> = w[1..].chars().collect();
            let mut j = 0;
            while j < s.len() {
                let c = s[j];
                let long = long_of(c).map(str::to_string).unwrap_or_else(|| c.to_string());
                if !SWITCHES.contains(&long.as_str()) {
                    let rest: String = s[j + 1..].iter().collect();
                    let rest = rest.strip_prefix('=').map(str::to_string).unwrap_or(rest);
                    opts.push((long, (!rest.is_empty()).then_some(rest), format!("-{c}")));
                    break;
                }
                opts.push((long, None, format!("-{c}")));
                j += 1;
            }
        }
        for (k, inline, orig) in opts {
            let takes = !SWITCHES.contains(&k.as_str());
            let val = if takes {
                match inline {
                    Some(v) => v,
                    None if i < words.len() => {
                        i += 1;
                        words[i - 1].clone()
                    }
                    None => return Err(format!("{orig} needs a value")),
                }
            } else {
                inline.unwrap_or_else(|| "true".into())
            };
            let shown = if takes { format!("{orig} {val}") } else { orig.clone() };
            let s = |v: &str| Node::Str(v.to_string());
            match k.as_str() {
                "detach" | "rm" | "attach" | "detach-keys" | "cidfile" => {}
                "interactive" => set(&mut svc, "stdin_open", Node::Bool(val != "false")),
                "tty" => set(&mut svc, "tty", Node::Bool(val != "false")),
                "privileged" => set(&mut svc, "privileged", Node::Bool(val != "false")),
                "init" => set(&mut svc, "init", Node::Bool(val != "false")),
                "read-only" => set(&mut svc, "read_only", Node::Bool(val != "false")),
                "name" => name = Some(val),
                "publish" => push(&mut lists, "ports", s(&val)),
                "expose" => push(&mut lists, "expose", s(&val)),
                "volume" => {
                    if let Some((src, _)) = val.split_once(':') {
                        named_volume(&mut volumes, src);
                    }
                    push(&mut lists, "volumes", s(&val));
                }
                "mount" => match mount(&val) {
                    Some((m, volume)) => {
                        if let Some(v) = volume {
                            named_volume(&mut volumes, &v);
                        }
                        push(&mut lists, "volumes", m);
                    }
                    None => ignored.push(shown),
                },
                "tmpfs" => push(&mut lists, "tmpfs", s(&val)),
                "env" => push(&mut lists, "environment", s(&val)),
                "env-file" => push(&mut lists, "env_file", s(&val)),
                "label" => push(&mut lists, "labels", s(&val)),
                "device" => push(&mut lists, "devices", s(&val)),
                "cap-add" => push(&mut lists, "cap_add", s(&val)),
                "cap-drop" => push(&mut lists, "cap_drop", s(&val)),
                "add-host" => push(&mut lists, "extra_hosts", s(&val)),
                "dns" => push(&mut lists, "dns", s(&val)),
                "dns-search" => push(&mut lists, "dns_search", s(&val)),
                "security-opt" => push(&mut lists, "security_opt", s(&val)),
                "sysctl" => push(&mut lists, "sysctls", s(&val)),
                "group-add" => push(&mut lists, "group_add", s(&val)),
                "restart" => set(&mut svc, "restart", s(&val)),
                "hostname" => set(&mut svc, "hostname", s(&val)),
                "domainname" => set(&mut svc, "domainname", s(&val)),
                "user" => set(&mut svc, "user", s(&val)),
                "workdir" => set(&mut svc, "working_dir", s(&val)),
                "entrypoint" => set(&mut svc, "entrypoint", s(&val)),
                "shm-size" => set(&mut svc, "shm_size", s(&val)),
                "memory" => set(&mut svc, "mem_limit", s(&val)),
                "memory-reservation" => set(&mut svc, "mem_reservation", s(&val)),
                "cpus" => set(&mut svc, "cpus", s(&val)),
                "pids-limit" => set(&mut svc, "pids_limit", s(&val)),
                "pid" => set(&mut svc, "pid", s(&val)),
                "ipc" => set(&mut svc, "ipc", s(&val)),
                "uts" => set(&mut svc, "uts", s(&val)),
                "userns" => set(&mut svc, "userns_mode", s(&val)),
                "stop-signal" => set(&mut svc, "stop_signal", s(&val)),
                "stop-timeout" => set(&mut svc, "stop_grace_period", s(&format!("{val}s"))),
                "platform" => set(&mut svc, "platform", s(&val)),
                "mac-address" => set(&mut svc, "mac_address", s(&val)),
                "runtime" => set(&mut svc, "runtime", s(&val)),
                "pull" => set(&mut svc, "pull_policy", s(&val)),
                "network" | "net" => match val.as_str() {
                    "bridge" | "default" => {}
                    "host" | "none" => set(&mut svc, "network_mode", s(&val)),
                    v if v.starts_with("container:") => set(&mut svc, "network_mode", s(v)),
                    v => networks.push(v.to_string()),
                },
                "gpus" => match gpu_devices(&val) {
                    Some(d) => gpus = Some(d),
                    None => ignored.push(shown),
                },
                "log-driver" => logging.push(("driver".into(), s(&val))),
                "log-opt" => match val.split_once('=') {
                    Some((a, b)) => log_opts.push((a.to_string(), s(b))),
                    None => ignored.push(shown),
                },
                "health-cmd" => health.insert(0, ("test".into(), Node::List(vec![s("CMD-SHELL"), s(&val)]))),
                "health-interval" => health.push(("interval".into(), s(&val))),
                "health-timeout" => health.push(("timeout".into(), s(&val))),
                "health-retries" => health.push(("retries".into(), s(&val))),
                "health-start-period" => health.push(("start_period".into(), s(&val))),
                _ => ignored.push(shown),
            }
        }
    }
    let image = image.ok_or("no image: the command line names none")?;
    let service = stack_name(name.as_deref().unwrap_or_else(|| image_name(&image)));

    let mut body: Vec<(String, Node)> = vec![("image".into(), Node::Str(image.clone()))];
    body.extend(svc);
    for (k, l) in lists {
        body.push((k.to_string(), Node::List(l)));
    }
    if !command.is_empty() {
        body.push(("command".into(), Node::List(command.into_iter().map(Node::Str).collect())));
    }
    if !log_opts.is_empty() {
        logging.push(("options".into(), Node::Map(log_opts)));
    }
    if !logging.is_empty() {
        body.push(("logging".into(), Node::Map(logging)));
    }
    if !health.is_empty() {
        body.push(("healthcheck".into(), Node::Map(health)));
    }
    if let Some(g) = gpus {
        let dev = Node::Map(vec![
            ("driver".into(), Node::Str("nvidia".into())),
            g,
            ("capabilities".into(), Node::List(vec![Node::Str("gpu".into())])),
        ]);
        body.push((
            "deploy".into(),
            Node::Map(vec![(
                "resources".into(),
                Node::Map(vec![("reservations".into(), Node::Map(vec![("devices".into(), Node::List(vec![dev]))]))]),
            )]),
        ));
    }
    if !networks.is_empty() {
        body.push(("networks".into(), Node::List(networks.iter().map(|n| Node::Str(n.clone())).collect())));
    }
    let mut top = vec![("services".to_string(), Node::Map(vec![(service.clone(), Node::Map(body))]))];
    if !networks.is_empty() {
        // a network named on the command line exists already: the stack joins it
        top.push((
            "networks".into(),
            Node::Map(networks.iter().map(|n| (n.clone(), Node::Map(vec![("external".into(), Node::Bool(true))]))).collect()),
        ));
    }
    if !volumes.is_empty() {
        // under its own name (compose would put the stack's in front): the data of a volume
        // that exists already stays in use, and a missing one is created
        top.push((
            "volumes".into(),
            Node::Map(volumes.iter().map(|v| (v.clone(), Node::Map(vec![("name".into(), Node::Str(v.clone()))]))).collect()),
        ));
    }
    let mut compose = String::new();
    emit_map(&top, 0, &mut compose);
    Ok(Converted { compose, name: service, ignored })
}

/// A compose file for one image chosen from a registry: its declared ports published on the
/// same numbers, its volumes as folders of the stack (`./config`); its environment defaults
/// stay in the image (internal values mostly, the app's documentation tells which to set).
/// `cfg` is `None` when the configuration could not be read.
pub fn from_image(image: &str, cfg: Option<&crate::registry::ImageConfig>) -> Converted {
    let service = stack_name(image_name(image));
    let mut body: Vec<(String, Node)> = vec![
        ("image".into(), Node::Str(image.to_string())),
        ("restart".into(), Node::Str("unless-stopped".into())),
    ];
    if let Some(c) = cfg {
        let ports: Vec<Node> = c
            .ports
            .iter()
            .filter_map(|p| {
                let (n, proto) = p.split_once('/').unwrap_or((p.as_str(), "tcp"));
                n.parse::<u16>().ok().map(|n| {
                    Node::Str(if proto == "tcp" { format!("{n}:{n}") } else { format!("{n}:{n}/{proto}") })
                })
            })
            .collect();
        if !ports.is_empty() {
            body.push(("ports".into(), Node::List(ports)));
        }
        let mut used: Vec<String> = Vec::new();
        let vols: Vec<Node> = c
            .volumes
            .iter()
            .filter(|v| v.starts_with('/'))
            .map(|v| {
                let base = stack_name(v.trim_end_matches('/').rsplit('/').next().unwrap_or("data"));
                let mut name = base.clone();
                let mut i = 2;
                while used.contains(&name) {
                    name = format!("{base}-{i}");
                    i += 1;
                }
                used.push(name.clone());
                Node::Str(format!("./{name}:{v}"))
            })
            .collect();
        if !vols.is_empty() {
            body.push(("volumes".into(), Node::List(vols)));
        }
    }
    let top = vec![("services".to_string(), Node::Map(vec![(service.clone(), Node::Map(body))]))];
    let mut compose = String::new();
    emit_map(&top, 0, &mut compose);
    Converted { compose, name: service, ignored: Vec::new() }
}

/// Adds a volume source to the named volumes, when it is one: not a path nor a variable.
fn named_volume(volumes: &mut Vec<String>, src: &str) {
    let name = src.starts_with(|c: char| c.is_ascii_alphanumeric())
        && src.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if name && !volumes.iter().any(|v| v == src) {
        volumes.push(src.to_string());
    }
}

/// `--gpus`: `all`, a number (`2`, `count=2`) or devices (`device=0`, `"device=0,1"`) as the
/// key of a compose device reservation.
fn gpu_devices(v: &str) -> Option<(String, Node)> {
    let v = v.trim_matches('"');
    if let Some(ids) = v.strip_prefix("device=") {
        let ids: Vec<&str> = ids.split(',').collect();
        return ids
            .iter()
            .all(|d| !d.is_empty() && !d.contains('='))
            .then(|| ("device_ids".into(), Node::List(ids.iter().map(|d| Node::Str(d.to_string())).collect())));
    }
    let n = v.strip_prefix("count=").unwrap_or(v);
    (n == "all" || n.parse::<u32>().is_ok()).then(|| ("count".into(), Node::Str(n.into())))
}

/// `--mount type=bind,source=/a,target=/b,readonly` in the long volume syntax, and the
/// named volume it uses (`type=volume`, also without a type, as Docker reads it).
fn mount(spec: &str) -> Option<(Node, Option<String>)> {
    let mut out: Vec<(String, Node)> = Vec::new();
    let mut bind: Vec<(String, Node)> = Vec::new();
    let mut volume = None;
    if !spec.split(',').any(|p| p.starts_with("type=")) {
        out.push(("type".into(), Node::Str("volume".into())));
    }
    let is_volume = !out.is_empty() || spec.split(',').any(|p| p == "type=volume");
    for part in spec.split(',') {
        let (k, v) = part.split_once('=').unwrap_or((part, "true"));
        match k {
            "type" => out.push(("type".into(), Node::Str(v.into()))),
            "source" | "src" => {
                volume = is_volume.then(|| v.to_string());
                out.push(("source".into(), Node::Str(v.into())));
            }
            "target" | "destination" | "dst" => out.push(("target".into(), Node::Str(v.into()))),
            "readonly" | "ro" => out.push(("read_only".into(), Node::Bool(v != "false" && v != "0"))),
            "bind-propagation" => bind.push(("propagation".into(), Node::Str(v.into()))),
            _ => return None,
        }
    }
    if !bind.is_empty() {
        out.push(("bind".into(), Node::Map(bind)));
    }
    out.iter().any(|(k, _)| k == "target").then_some((Node::Map(out), volume))
}

/// A double-quoted YAML scalar.
fn quote(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\t' => o.push_str("\\t"),
            c if c.is_control() => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// A map key: plain when it is a simple name, quoted otherwise.
fn key(k: &str) -> String {
    if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')) {
        k.to_string()
    } else {
        quote(k)
    }
}

fn emit_map(m: &[(String, Node)], indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    for (k, v) in m {
        match v {
            Node::Str(s) => out.push_str(&format!("{pad}{}: {}\n", key(k), quote(s))),
            Node::Bool(b) => out.push_str(&format!("{pad}{}: {b}\n", key(k))),
            Node::List(l) => {
                out.push_str(&format!("{pad}{}:\n", key(k)));
                emit_list(l, indent + 2, out);
            }
            Node::Map(m2) => {
                out.push_str(&format!("{pad}{}:\n", key(k)));
                emit_map(m2, indent + 2, out);
            }
        }
    }
}

fn emit_list(l: &[Node], indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    for v in l {
        match v {
            Node::Str(s) => out.push_str(&format!("{pad}- {}\n", quote(s))),
            Node::Bool(b) => out.push_str(&format!("{pad}- {b}\n")),
            Node::List(l2) => {
                out.push_str(&format!("{pad}-\n"));
                emit_list(l2, indent + 2, out);
            }
            Node::Map(m) => {
                // first key on the dash line, the others aligned under it
                let mut first = String::new();
                emit_map(m, indent + 2, &mut first);
                let trimmed = first.get(indent + 2..).unwrap_or("").to_string();
                out.push_str(&format!("{pad}- {trimmed}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_like_a_shell() {
        assert_eq!(
            split_words("docker run -e 'A=b c' -e \"X=\\\"y\\\"\" \\\n  img").unwrap(),
            vec!["docker", "run", "-e", "A=b c", "-e", "X=\"y\"", "img"]
        );
        assert!(split_words("run 'x").is_err());
    }

    #[test]
    fn a_typical_command() {
        let c = convert(
            "docker run -d --name=Jelly_fin --restart unless-stopped -p 8096:8096 -p8920:8920/tcp \
             -v /volume1/media:/media:ro -e TZ=Europe/Rome -e PUID=1000 --device /dev/dri \
             --network host --frobnicate x --log-opt max-size=10m \
             lscr.io/linuxserver/jellyfin:10.11.0 --flag value",
        )
        .unwrap();
        assert_eq!(c.name, "jelly_fin");
        assert_eq!(c.ignored, vec!["--frobnicate x"]);
        let expected = "services:\n  jelly_fin:\n    image: \"lscr.io/linuxserver/jellyfin:10.11.0\"\n    restart: \"unless-stopped\"\n    network_mode: \"host\"\n    ports:\n      - \"8096:8096\"\n      - \"8920:8920/tcp\"\n    volumes:\n      - \"/volume1/media:/media:ro\"\n    environment:\n      - \"TZ=Europe/Rome\"\n      - \"PUID=1000\"\n    devices:\n      - \"/dev/dri\"\n    command:\n      - \"--flag\"\n      - \"value\"\n    logging:\n      options:\n        max-size: \"10m\"\n";
        assert_eq!(c.compose, expected);
    }

    #[test]
    fn grouped_short_options_mounts_gpus_and_networks() {
        let c = convert(
            "sudo docker run -dit --rm -p80:80 --mount type=bind,src=/a,dst=/b,readonly \
             --gpus all --network proxy --health-cmd 'curl -f http://localhost' nginx:1.27 nginx -g 'daemon off;'",
        )
        .unwrap();
        assert!(c.ignored.is_empty(), "{:?}", c.ignored);
        assert_eq!(c.name, "nginx");
        let y = &c.compose;
        for needle in [
            "    stdin_open: true\n",
            "    tty: true\n",
            "      - \"80:80\"\n",
            "      - type: \"bind\"\n        source: \"/a\"\n        target: \"/b\"\n        read_only: true\n",
            "    command:\n      - \"nginx\"\n      - \"-g\"\n      - \"daemon off;\"\n",
            "      test:\n        - \"CMD-SHELL\"\n        - \"curl -f http://localhost\"\n",
            "            - driver: \"nvidia\"\n              count: \"all\"\n",
            "    networks:\n      - \"proxy\"\n",
            "networks:\n  proxy:\n    external: true\n",
        ] {
            assert!(y.contains(needle), "missing {needle:?} in\n{y}");
        }
    }

    /// Named volumes are declared under their own name: undeclared, compose refuses the
    /// file; without the name, it would start on an empty volume of the stack.
    #[test]
    fn named_volumes_are_declared() {
        let c = convert("docker run -v db_data:/var/lib/db -v db_data:/again:ro -v ./conf:/conf -v /anon -v $DIR:/d --mount src=cache,dst=/cache --mount type=bind,src=/a,dst=/b db:16").unwrap();
        assert!(c.ignored.is_empty(), "{:?}", c.ignored);
        assert!(c.compose.contains("      - type: \"volume\"\n        source: \"cache\"\n        target: \"/cache\"\n"), "{}", c.compose);
        assert!(
            c.compose.ends_with("\nvolumes:\n  db_data:\n    name: \"db_data\"\n  cache:\n    name: \"cache\"\n"),
            "{}",
            c.compose
        );
        assert!(!convert("docker run -v /a:/b x").unwrap().compose.contains("\nvolumes:"));
    }

    /// A literal `$` is written `$$` (compose would read a variable), one the shell expands
    /// stays for the stack's `.env`.
    #[test]
    fn literal_dollars_are_escaped() {
        let c = convert(r#"docker run -e 'PASS=a$b$c' -e "X=\$1" -e Y=\$z -v "$HOME/data:/data" app"#).unwrap();
        for needle in ["\"PASS=a$$b$$c\"", "\"X=$$1\"", "\"Y=$$z\"", "\"$HOME/data:/data\""] {
            assert!(c.compose.contains(needle), "missing {needle} in\n{}", c.compose);
        }
    }

    #[test]
    fn gpus_by_device_and_count() {
        let gpus = |v: &str| convert(&format!("docker run --gpus {v} app")).unwrap();
        assert!(gpus("2").compose.contains("count: \"2\"\n"));
        assert!(gpus("device=0").compose.contains("              device_ids:\n                - \"0\"\n"));
        assert!(gpus("'\"device=0,GPU-1\"'").compose.contains("                - \"0\"\n                - \"GPU-1\"\n"));
        let odd = gpus("all,capabilities=utility");
        assert_eq!(odd.ignored, ["--gpus all,capabilities=utility"]);
        assert!(!odd.compose.contains("deploy:"));
    }

    #[test]
    fn errors() {
        assert!(convert("docker run -d").is_err());
        assert!(convert("docker run -p").is_err());
        assert_eq!(convert("busybox").unwrap().name, "busybox");
        assert_eq!(convert("run ghcr.io/a/B.c:1@sha256:00").unwrap().name, "b-c");
    }

    #[test]
    fn a_file_from_an_image() {
        let cfg = crate::registry::ImageConfig {
            ports: vec!["8096/tcp".into(), "1900/udp".into(), "x/tcp".into()],
            volumes: vec!["/config".into(), "/data/config".into(), "rel".into()],
            env: vec!["TZ=Etc/UTC".into()],
        };
        let c = from_image("lscr.io/linuxserver/jellyfin:10.11.0", Some(&cfg));
        assert_eq!(c.name, "jellyfin");
        assert_eq!(
            c.compose,
            "services:\n  jellyfin:\n    image: \"lscr.io/linuxserver/jellyfin:10.11.0\"\n    restart: \"unless-stopped\"\n    ports:\n      - \"8096:8096\"\n      - \"1900:1900/udp\"\n    volumes:\n      - \"./config:/config\"\n      - \"./config-2:/data/config\"\n"
        );
        assert_eq!(from_image("nginx:1.27", None).compose, "services:\n  nginx:\n    image: \"nginx:1.27\"\n    restart: \"unless-stopped\"\n");
    }
}
