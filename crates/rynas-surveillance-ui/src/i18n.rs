//! Texts of the Surveillance interface in the shell's language (the `lang` the shell sets on the
//! page), American English when a language has no text.

/// The page's language as the shell set it (`it`, `zh-CN`, …), `en` without one.
pub fn lang() -> String {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.document_element())
        .and_then(|e| e.get_attribute("lang"))
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| "en".into())
}

/// The text of `key` in `lang`.
pub fn text(lang: &str, key: &str) -> &'static str {
    let base = lang.split('-').next().unwrap_or(lang);
    let found = match base {
        "it" => it(key),
        "ru" => ru(key),
        "zh" => zh(key),
        _ => None,
    };
    let ix = match base {
        "it" => 1,
        "ru" => 2,
        "zh" => 3,
        _ => 0,
    };
    found.or_else(|| v1(ix, key)).or_else(|| en(key)).or_else(|| v1(0, key)).unwrap_or("")
}

/// The text of `key` in the page's language.
pub fn t(key: &str) -> &'static str {
    text(&lang(), key)
}

fn en(key: &str) -> Option<&'static str> {
    Some(match key {
        "title" => "Surveillance",
        "back" => "Back to rynas",
        "nav.live" => "Live",
        "nav.timeline" => "Timeline",
        "nav.events" => "Events",
        "nav.alerts" => "Alerts",
        "nav.cameras" => "Cameras",
        "nav.settings" => "Settings",
        "loading" => "Loading…",
        "missing" => "The Surveillance plugin is not installed or not running.",
        "error" => "Surveillance could not be reached.",
        "retry" => "Try again",
        "empty.title" => "No cameras yet",
        "empty.text" => "Cameras you add appear here, with their live view, recordings and events.",
        _ => return None,
    })
}

fn it(key: &str) -> Option<&'static str> {
    Some(match key {
        "title" => "Videosorveglianza",
        "back" => "Torna a rynas",
        "nav.live" => "Dal vivo",
        "nav.timeline" => "Cronologia",
        "nav.events" => "Eventi",
        "nav.alerts" => "Avvisi",
        "nav.cameras" => "Telecamere",
        "nav.settings" => "Impostazioni",
        "loading" => "Caricamento…",
        "missing" => "Il plugin Videosorveglianza non è installato o non è in funzione.",
        "error" => "Impossibile raggiungere Videosorveglianza.",
        "retry" => "Riprova",
        "empty.title" => "Ancora nessuna telecamera",
        "empty.text" => "Le telecamere che aggiungi compaiono qui, con la visione dal vivo, le registrazioni e gli eventi.",
        _ => return None,
    })
}

fn ru(key: &str) -> Option<&'static str> {
    Some(match key {
        "title" => "Видеонаблюдение",
        "back" => "Назад в rynas",
        "nav.live" => "Онлайн",
        "nav.timeline" => "Хронология",
        "nav.events" => "События",
        "nav.alerts" => "Оповещения",
        "nav.cameras" => "Камеры",
        "nav.settings" => "Настройки",
        "loading" => "Загрузка…",
        "missing" => "Плагин «Видеонаблюдение» не установлен или не запущен.",
        "error" => "Не удалось связаться с «Видеонаблюдением».",
        "retry" => "Повторить",
        "empty.title" => "Камер пока нет",
        "empty.text" => "Добавленные камеры появятся здесь — с живым видео, записями и событиями.",
        _ => return None,
    })
}

fn zh(key: &str) -> Option<&'static str> {
    Some(match key {
        "title" => "视频监控",
        "back" => "返回 rynas",
        "nav.live" => "实时",
        "nav.timeline" => "时间线",
        "nav.events" => "事件",
        "nav.alerts" => "警报",
        "nav.cameras" => "摄像头",
        "nav.settings" => "设置",
        "loading" => "正在加载…",
        "missing" => "视频监控插件未安装或未运行。",
        "error" => "无法连接视频监控。",
        "retry" => "重试",
        "empty.title" => "还没有摄像头",
        "empty.text" => "添加的摄像头会显示在这里，包括实时画面、录像和事件。",
        _ => return None,
    })
}

// --- V1: texts with values, dates, numbers (work package G) ------------------------------------

/// The text of `key` with its `{name}` placeholders filled.
pub fn tf(key: &str, args: &[(&str, &str)]) -> String {
    let mut s = t(key).to_string();
    for (k, v) in args {
        s = s.replace(&format!("{{{k}}}"), v);
    }
    s
}

fn locales() -> js_sys::Array {
    js_sys::Array::of1(&wasm_bindgen::JsValue::from_str(&lang()))
}

fn options(pairs: &[(&str, &str)]) -> js_sys::Object {
    let o = js_sys::Object::new();
    for (k, v) in pairs {
        let _ = js_sys::Reflect::set(&o, &(*k).into(), &(*v).into());
    }
    o
}

/// The time format preference the shell published (`h23`, `h12`), `None`: the locale's.
fn hour_cycle() -> Option<String> {
    web_sys::window()?.document()?.document_element()?.get_attribute("data-hour-cycle").filter(|h| !h.is_empty())
}

fn date_of(ms: u64, pairs: &[(&str, &str)]) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms as f64));
    let o = options(pairs);
    if let Some(h) = hour_cycle() {
        let _ = js_sys::Reflect::set(&o, &"hourCycle".into(), &h.into());
    }
    d.to_locale_string(&lang(), &o).as_string().unwrap_or_default()
}

/// Day and time (minutes) of a Unix time in milliseconds.
pub fn when(ms: u64) -> String {
    date_of(ms, &[("day", "numeric"), ("month", "short"), ("year", "numeric"), ("hour", "2-digit"), ("minute", "2-digit")])
}

/// Time of day with seconds (the walk test's events).
pub fn clock(ms: u64) -> String {
    date_of(ms, &[("hour", "2-digit"), ("minute", "2-digit"), ("second", "2-digit")])
}

/// V3: hours and minutes of a Unix time in milliseconds ("07:00").
pub fn hm(ms: u64) -> String {
    date_of(ms, &[("hour", "2-digit"), ("minute", "2-digit")])
}

fn now_ms() -> f64 {
    js_sys::Date::now()
}

/// How long ago a Unix time in milliseconds was ("5 minutes ago", "now").
pub fn ago(ms: u64) -> String {
    let s = ((now_ms() - ms as f64) / 1000.0).max(0.0);
    let (v, u) = if s < 45.0 {
        (s.round(), "second")
    } else if s < 2700.0 {
        ((s / 60.0).round(), "minute")
    } else if s < 79200.0 {
        ((s / 3600.0).round(), "hour")
    } else {
        ((s / 86400.0).round(), "day")
    };
    let f = js_sys::Intl::RelativeTimeFormat::new(&locales(), &options(&[("numeric", "auto")]));
    f.format(-v, u).as_string().unwrap_or_default()
}

/// Seconds left until a Unix time in milliseconds (0 when past).
pub fn secs_until(ms: u64) -> u64 {
    ((ms as f64 - now_ms()) / 1000.0).max(0.0).ceil() as u64
}

fn number_with(n: f64, pairs: &[(&str, &str)]) -> String {
    let f = js_sys::Intl::NumberFormat::new(&locales(), &options(pairs));
    f.format().call1(&wasm_bindgen::JsValue::NULL, &wasm_bindgen::JsValue::from_f64(n)).ok().and_then(|v| v.as_string()).unwrap_or_else(|| n.to_string())
}

/// A number in the page's locale.
pub fn num(n: f64) -> String {
    number_with(n, &[("maximumFractionDigits", "1")])
}

/// A quantity with a unit word of `Intl` (`second`, `hour`, `day`, `gigabyte`, `millisecond`).
pub fn unit(n: f64, unit: &str) -> String {
    number_with(n, &[("style", "unit"), ("unit", unit), ("unitDisplay", "short"), ("maximumFractionDigits", "1")])
}

/// A span of time in the unit that reads best ("8 sec", "-1 hr", "10 hr", "3 days"), sign kept.
pub fn dur(secs: f64) -> String {
    let a = secs.abs();
    if a < 90.0 {
        unit(secs, "second")
    } else if a < 5400.0 {
        unit((secs / 60.0).round(), "minute")
    } else if a < 129_600.0 {
        unit((secs / 3600.0 * 10.0).round() / 10.0, "hour")
    } else {
        unit((secs / 86400.0 * 10.0).round() / 10.0, "day")
    }
}

/// A bit rate ("4.1 Mb/s").
pub fn bitrate(bps: u32) -> String {
    if bps >= 1_000_000 {
        unit(bps as f64 / 1e6, "megabit-per-second")
    } else {
        unit(bps as f64 / 1e3, "kilobit-per-second")
    }
}

/// The text of a V1 key in language `ix` (0 en, 1 it, 2 ru, 3 zh-CN).
fn v1(ix: usize, key: &str) -> Option<&'static str> {
    rows().find(|(k, _)| *k == key).map(|(_, l)| l[ix])
}

/// Every row of the tables.
fn rows() -> impl Iterator<Item = &'static (&'static str, [&'static str; 4])> {
    V1.iter().chain(V4.iter()).chain(V5.iter()).chain(SPACE.iter()).chain(APP.iter()).chain(RESTART.iter())
}

/// Camera restart (maintainer's decision of 2026-12-15): the button, its dialog, the last
/// restart, the automatic restart's setting and its alerts.
pub const RESTART: &[(&str, [&str; 4])] = &[
    ("rs.title", ["Restart", "Riavvio", "Перезапуск", "重启"]),
    ("rs.button", ["Restart camera", "Riavvia la telecamera", "Перезапустить камеру", "重启摄像头"]),
    ("rs.lead", ["Restarting the camera helps when it answers but sends no video.", "Riavviare la telecamera aiuta quando risponde ma non invia il video.", "Перезапуск помогает, когда камера отвечает, но не передаёт видео.", "当摄像头有响应但不发送视频时，重启会有帮助。"]),
    ("rs.confirm.title", ["Restart {name}?", "Riavviare {name}?", "Перезапустить {name}?", "重启 {name}？"]),
    ("rs.confirm.text", ["The camera will be unavailable for about 2 minutes: no live view and no recording meanwhile.", "La telecamera non sarà disponibile per circa 2 minuti: niente visione dal vivo né registrazione nel frattempo.", "Камера будет недоступна примерно 2 минуты: в это время нет ни онлайн-просмотра, ни записи.", "摄像头将在约 2 分钟内不可用：期间没有实时画面，也不会录像。"]),
    ("rs.do", ["Restart", "Riavvia", "Перезапустить", "重启"]),
    ("rs.sending", ["Restarting…", "Riavvio…", "Перезапуск…", "正在重启…"]),
    ("rs.sent", ["The camera is restarting. It will be back in about 2 minutes.", "La telecamera si sta riavviando. Tornerà tra circa 2 minuti.", "Камера перезапускается. Она вернётся примерно через 2 минуты.", "摄像头正在重启，约 2 分钟后恢复。"]),
    ("rs.none", ["Not restarted by rynas yet.", "Non ancora riavviata da rynas.", "rynas её ещё не перезапускал.", "rynas 尚未重启过此摄像头。"]),
    ("rs.at.auto", ["Restarted at {time} (automatic)", "Riavviata alle {time} (automatico)", "Перезапущена в {time} (автоматически)", "已于 {time} 重启（自动）"]),
    ("rs.at.user", ["Restarted at {time} by {user}", "Riavviata alle {time} da {user}", "Перезапущена в {time} пользователем {user}", "已于 {time} 由 {user} 重启"]),
    ("rs.o.waiting", ["Waiting for the video…", "In attesa del video…", "Ожидание видео…", "正在等待视频…"]),
    ("rs.o.video_back", ["The video came back.", "Il video è tornato.", "Видео вернулось.", "视频已恢复。"]),
    ("rs.o.no_video", ["The camera answered again but its video did not come back.", "La telecamera ha risposto di nuovo ma il video non è tornato.", "Камера снова отвечает, но видео не вернулось.", "摄像头已重新响应，但视频没有恢复。"]),
    ("rs.o.failed", ["The camera did not take the restart.", "La telecamera non ha accettato il riavvio.", "Камера не приняла перезапуск.", "摄像头未接受重启命令。"]),
    ("rs.paused", ["Automatic restarts are paused until the video comes back or you restart the camera.", "I riavvii automatici sono sospesi finché il video non torna o finché non riavvii la telecamera.", "Автоматические перезапуски приостановлены, пока видео не вернётся или пока вы не перезапустите камеру.", "自动重启已暂停，直到视频恢复或你手动重启摄像头。"]),
    ("rs.no.protocol", ["This camera cannot be restarted from rynas: its streams were typed by hand, without a control protocol (ONVIF, ISAPI or the camera's CGI).", "Questa telecamera non si può riavviare da rynas: i suoi flussi sono stati inseriti a mano, senza un protocollo di controllo (ONVIF, ISAPI o la CGI della telecamera).", "Эту камеру нельзя перезапустить из rynas: её потоки заданы вручную, без протокола управления (ONVIF, ISAPI или CGI камеры).", "无法从 rynas 重启此摄像头：其视频流是手动输入的，没有控制协议（ONVIF、ISAPI 或摄像头 CGI）。"]),
    ("rs.no.creds", ["Set the camera's user name and password to restart it.", "Imposta nome utente e password della telecamera per poterla riavviare.", "Чтобы перезапустить камеру, задайте её имя пользователя и пароль.", "设置摄像头的用户名和密码后才能重启。"]),
    ("rs.no.disabled", ["Enable the camera to restart it.", "Attiva la telecamera per poterla riavviare.", "Чтобы перезапустить камеру, включите её.", "启用摄像头后才能重启。"]),
    ("rs.auto", ["Restart automatically when the video is missing", "Riavvia automaticamente quando manca il video", "Перезапускать автоматически, когда нет видео", "视频中断时自动重启"]),
    ("rs.auto.help", ["When the camera answers but its video has been missing for 10 minutes, rynas restarts it, at most once every 6 hours, and sends an alert.", "Quando la telecamera risponde ma il video manca da 10 minuti, rynas la riavvia, al massimo una volta ogni 6 ore, e invia un avviso.", "Если камера отвечает, но видео нет 10 минут, rynas перезапускает её не чаще раза в 6 часов и отправляет оповещение.", "当摄像头有响应但视频已中断 10 分钟时，rynas 会重启它（每 6 小时最多一次）并发送警报。"]),
    ("rs.auto.none", ["Not available: this camera's protocol cannot restart it.", "Non disponibile: il protocollo di questa telecamera non permette di riavviarla.", "Недоступно: протокол этой камеры не позволяет её перезапустить.", "不可用：此摄像头的协议无法重启它。"]),
    ("al.f.restarted", ["rynas restarted the camera because its video was missing (and when that did not help)", "rynas ha riavviato la telecamera perché mancava il video (e quando non è servito)", "rynas перезапустил камеру, потому что не было видео (и если это не помогло)", "rynas 因视频中断重启了摄像头（以及重启无效时）"]),
    ("al.pb.camera_restarted", ["Restarted, the video was missing", "Riavviata, mancava il video", "Перезапущена: не было видео", "已重启：视频中断"]),
    ("al.pb.restart_failed", ["Restart did not bring the video back", "Il riavvio non ha riportato il video", "Перезапуск не вернул видео", "重启未能恢复视频"]),
];

/// V6: the Android app dialog.
pub const APP: &[(&str, [&str; 4])] = &[
    ("app.button", ["Android app", "App Android", "Приложение для Android", "Android 应用"]),
    ("app.title", ["RyNAS Surveillance for Android", "RyNAS Surveillance per Android", "RyNAS Surveillance для Android", "RyNAS Surveillance Android 版"]),
    ("app.lead", ["Watch the cameras live, browse the recordings and get motion alerts that open the clip, on your phone.", "Guarda le telecamere dal vivo, sfoglia le registrazioni e ricevi gli avvisi di movimento che aprono la clip, sul telefono.", "Смотрите камеры в реальном времени, просматривайте записи и получайте оповещения о движении, которые открывают нужный фрагмент, прямо на телефоне.", "在手机上实时查看摄像头、浏览录像，并接收可直接打开片段的移动提醒。"]),
    ("app.scan", ["Scan the code with the phone to download the app, then pair it with this NAS from the app.", "Inquadra il codice col telefono per scaricare l'app, poi abbinala a questo NAS dall'app.", "Отсканируйте код телефоном, чтобы скачать приложение, затем свяжите его с этим NAS в приложении.", "用手机扫描二维码下载应用，然后在应用中将其与此 NAS 配对。"]),
    ("app.version", ["Version {version} · {size}", "Versione {version} · {size}", "Версия {version} · {size}", "版本 {version} · {size}"]),
    ("app.download", ["Download the app", "Scarica l'app", "Скачать приложение", "下载应用"]),
    ("app.requires", ["Android 12 or later.", "Android 12 o successivo.", "Android 12 или новее.", "需要 Android 12 或更高版本。"]),
    ("app.qr", ["QR code of the app's download address", "Codice QR dell'indirizzo per scaricare l'app", "QR-код адреса для скачивания приложения", "应用下载地址的二维码"]),
];

/// The recordings space (maintainer's decisions of 2026-12-15): folders, margins, caps, the
/// camera's limit behaviour and folder, removing a camera with or without its recordings.
pub const SPACE: &[(&str, [&str; 4])] = &[
    ("store.lead2", ["Recordings are kept in a folder of their own on a data volume. You can add folders on other volumes and choose one per camera.", "Le registrazioni sono conservate in una cartella dedicata su un volume dati. Puoi aggiungere cartelle su altri volumi e sceglierne una per ogni telecamera.", "Записи хранятся в отдельной папке на томе данных. Можно добавить папки на других томах и выбрать папку для каждой камеры.", "录像保存在数据卷上的专用文件夹中。可以在其他卷上添加文件夹，并为每个摄像头选择一个。"]),
    ("store.folders", ["Recordings folders", "Cartelle delle registrazioni", "Папки для записей", "录像文件夹"]),
    ("store.default", ["Default", "Predefinita", "По умолчанию", "默认"]),
    ("store.folder.not_ready", ["This folder cannot be used right now (is its volume available?). Its recordings are kept.", "Ora questa cartella non è utilizzabile (il suo volume è disponibile?). Le sue registrazioni restano.", "Эту папку сейчас нельзя использовать (доступен ли её том?). Записи в ней сохраняются.", "此文件夹当前无法使用（其所在卷是否可用？）。其中的录像会保留。"]),
    ("store.recorded.v", ["{size} ({locked} locked)", "{size} ({locked} protette)", "{size} ({locked} защищено)", "{size}（{locked} 已锁定）"]),
    ("store.margin", ["Keep free", "Spazio da lasciare libero", "Оставлять свободным", "保留可用空间"]),
    ("store.margin.unit", ["Unit", "Unità", "Единица", "单位"]),
    ("store.margin.pct", ["% of the volume", "% del volume", "% тома", "卷的百分比"]),
    ("store.margin.pct_v", ["{n} % of the volume", "{n} % del volume", "{n} % тома", "卷的 {n}%"]),
    ("store.margin.gb", ["GB", "GB", "ГБ", "GB"]),
    ("store.margin.help", ["When the volume's free space drops below this, the oldest recordings in this folder are deleted (locked ones never). An alert says so.", "Quando lo spazio libero del volume scende sotto questo valore, vengono eliminate le registrazioni più vecchie di questa cartella (mai quelle protette). Un avviso lo segnala.", "Когда свободное место на томе становится меньше этого значения, удаляются самые старые записи этой папки (защищённые никогда). Об этом сообщает оповещение.", "当卷的可用空间低于此值时，会删除此文件夹中最早的录像（已锁定的除外），并发出提醒。"]),
    ("store.cap", ["Size limit", "Limite di dimensione", "Предел размера", "大小上限"]),
    ("store.cap.none", ["No limit", "Nessun limite", "Без ограничения", "无上限"]),
    ("store.cap.help", ["Optional: the most all recordings in this folder may take. Leave it empty for no limit.", "Facoltativo: lo spazio massimo che possono occupare tutte le registrazioni di questa cartella. Lascia vuoto per nessun limite.", "Необязательно: сколько максимум могут занимать все записи этой папки. Оставьте пустым, чтобы не ограничивать.", "可选：此文件夹中所有录像最多可占用的空间。留空表示不限制。"]),
    ("store.cameras", ["Cameras", "Telecamere", "Камеры", "摄像头"]),
    ("store.cameras.none", ["No camera records here", "Nessuna telecamera registra qui", "Сюда не пишет ни одна камера", "没有摄像头录像到此处"]),
    ("store.rotated", ["The oldest recordings were deleted to keep space free (last at {time}).", "Le registrazioni più vecchie sono state eliminate per mantenere spazio libero (l'ultima volta {time}).", "Самые старые записи удалены, чтобы сохранить свободное место (последний раз {time}).", "为保留可用空间，已删除最早的录像（最近一次：{time}）。"]),
    ("store.edit", ["Change limits", "Modifica i limiti", "Изменить пределы", "修改限制"]),
    ("store.remove", ["Remove folder", "Rimuovi la cartella", "Убрать папку", "移除文件夹"]),
    ("store.remove.title", ["Remove the folder on {volume}?", "Rimuovere la cartella su {volume}?", "Убрать папку на {volume}?", "移除 {volume} 上的文件夹？"]),
    ("store.remove.text", ["Cameras set to it record in the default folder from now on. The empty folder stays on the volume.", "Le telecamere impostate su questa cartella da ora registrano in quella predefinita. La cartella vuota resta sul volume.", "Камеры, настроенные на эту папку, теперь будут записывать в папку по умолчанию. Пустая папка остаётся на томе.", "设置为此文件夹的摄像头今后将录像到默认文件夹。空文件夹会保留在卷上。"]),
    ("store.remove.rec", ["It holds {size} of recordings: they are deleted first. Locked recordings are not deleted: unlock them before.", "Contiene {size} di registrazioni: vengono eliminate prima. Quelle protette non vengono eliminate: togli prima la protezione.", "В ней {size} записей: сначала они будут удалены. Защищённые записи не удаляются: сначала снимите защиту.", "其中有 {size} 的录像：会先将其删除。已锁定的录像不会删除：请先解除锁定。"]),
    ("store.remove.do", ["Remove", "Rimuovi", "Убрать", "移除"]),
    ("store.remove.do_rec", ["Delete recordings and remove", "Elimina le registrazioni e rimuovi", "Удалить записи и убрать", "删除录像并移除"]),
    ("store.add", ["Another volume", "Un altro volume", "Другой том", "其他卷"]),
    ("store.add.lead", ["Add a recordings folder on another volume; each camera then picks its folder in its settings.", "Aggiungi una cartella delle registrazioni su un altro volume; ogni telecamera sceglie poi la sua cartella nelle impostazioni.", "Добавьте папку для записей на другом томе; затем каждая камера выбирает свою папку в настройках.", "在其他卷上添加录像文件夹；之后每个摄像头可在其设置中选择文件夹。"]),
    ("store.add.open", ["Add a folder", "Aggiungi una cartella", "Добавить папку", "添加文件夹"]),
    ("store.add.volume", ["Volume for the new folder", "Volume per la nuova cartella", "Том для новой папки", "新文件夹所在的卷"]),
    ("store.add.do", ["Add folder", "Aggiungi la cartella", "Добавить папку", "添加文件夹"]),
    ("store.add.none", ["Every data volume already has a recordings folder.", "Ogni volume dati ha già una cartella delle registrazioni.", "На каждом томе данных уже есть папка для записей.", "每个数据卷都已有录像文件夹。"]),
    ("store.cleanup", ["Last cleanup of expired recordings: {time}", "Ultima pulizia delle registrazioni scadute: {time}", "Последняя очистка устаревших записей: {time}", "最近一次清理过期录像：{time}"]),
    ("store.err.margin", ["Enter a percentage from 1 to 90, or a size in GB above 0.", "Inserisci una percentuale da 1 a 90, oppure una dimensione in GB maggiore di 0.", "Введите процент от 1 до 90 или размер в ГБ больше 0.", "请输入 1 到 90 的百分比，或大于 0 的 GB 数。"]),
    ("store.err.cap", ["Enter a size in GB, or leave it empty.", "Inserisci una dimensione in GB, oppure lascia vuoto.", "Введите размер в ГБ или оставьте поле пустым.", "请输入以 GB 为单位的大小，或留空。"]),
    ("set.limit_action", ["At the camera's limit", "Al limite della telecamera", "При достижении предела камеры", "达到摄像头上限时"]),
    ("set.limit_action.help", ["The limit is its days to keep or its size quota. Stopping keeps what is there, alerts, and records again once under the limit (after deleting or unlocking recordings, or a higher limit). Live view keeps working.", "Il limite sono i giorni di conservazione o la quota di spazio. Fermando la registrazione resta ciò che c'è, arriva un avviso e si riprende a registrare appena si torna sotto il limite (eliminando o sbloccando registrazioni, o alzando il limite). La diretta continua a funzionare.", "Предел — это срок хранения или квота размера. При остановке имеющиеся записи остаются, приходит оповещение, а запись возобновляется, когда снова будет ниже предела (после удаления или снятия защиты, или повышения предела). Живое видео продолжает работать.", "上限指保留天数或大小配额。停止录像时会保留现有录像并发出提醒，回到上限以下后（删除或解锁录像，或提高上限）会重新录像。实时画面不受影响。"]),
    ("set.limit.delete", ["Delete the oldest recordings", "Elimina le registrazioni più vecchie", "Удалять самые старые записи", "删除最早的录像"]),
    ("set.limit.stop", ["Stop recording", "Ferma la registrazione", "Остановить запись", "停止录像"]),
    ("set.folder", ["Recordings folder", "Cartella delle registrazioni", "Папка для записей", "录像文件夹"]),
    ("set.folder.help", ["Where new recordings go. Recordings already made stay where they are and can still be played.", "Dove vanno le nuove registrazioni. Quelle già fatte restano dove sono e si possono ancora riprodurre.", "Куда сохраняются новые записи. Уже сделанные остаются на месте и по-прежнему воспроизводятся.", "新录像的存放位置。已有录像保留在原处，仍可播放。"]),
    ("set.folder.first", ["Default folder", "Cartella predefinita", "Папка по умолчанию", "默认文件夹"]),
    ("set.folder.first_v", ["Default folder ({volume})", "Cartella predefinita ({volume})", "Папка по умолчанию ({volume})", "默认文件夹（{volume}）"]),
    ("set.folder.gone", ["Folder {id} (removed)", "Cartella {id} (rimossa)", "Папка {id} (убрана)", "文件夹 {id}（已移除）"]),
    ("camerr.limit_reached", ["Recording stopped: the camera reached its limit (days to keep or size)", "Registrazione ferma: la telecamera ha raggiunto il suo limite (giorni o dimensione)", "Запись остановлена: камера достигла своего предела (срок или размер)", "录像已停止：摄像头已达到其上限（保留天数或大小）"]),
    ("cam.remove.text2", ["Its settings, events, permissions and stored credentials go.", "Spariscono impostazioni, eventi, permessi e credenziali memorizzate.", "Удаляются её настройки, события, права и сохранённые учётные данные.", "其设置、事件、权限和保存的凭据将被删除。"]),
    ("cam.remove.rec", ["Its recordings", "Le sue registrazioni", "Её записи", "其录像"]),
    ("cam.remove.keep", ["Keep the recordings", "Conserva le registrazioni", "Сохранить записи", "保留录像"]),
    ("cam.remove.keep.help", ["They stay in the timeline under this name until they expire after the default days to keep, and count toward the folders' limits.", "Restano nella timeline con questo nome finché scadono dopo i giorni di conservazione predefiniti, e contano nei limiti delle cartelle.", "Они остаются на шкале времени под этим именем, пока не истечёт срок хранения по умолчанию, и учитываются в пределах папок.", "录像以此名称保留在时间轴中，直到按默认保留天数过期，并计入文件夹的限制。"]),
    ("cam.remove.delete", ["Delete the recordings", "Elimina le registrazioni", "Удалить записи", "删除录像"]),
    ("cam.remove.delete.help", ["Every recording of this camera is deleted now, locked ones too.", "Tutte le registrazioni di questa telecamera vengono eliminate subito, anche quelle protette.", "Все записи этой камеры удаляются сразу, включая защищённые.", "此摄像头的所有录像将立即删除，包括已锁定的。"]),
    ("tl.lane.removed", ["{name} (removed)", "{name} (rimossa)", "{name} (убрана)", "{name}（已移除）"]),
    ("al.f.rotation", ["The oldest recordings were deleted to keep space free", "Le registrazioni più vecchie sono state eliminate per mantenere spazio libero", "Самые старые записи удалены, чтобы сохранить свободное место", "为保留可用空间删除了最早的录像"]),
    ("al.f.limit_reached", ["Recording stopped at the camera's limit", "La registrazione si è fermata al limite della telecamera", "Запись остановлена на пределе камеры", "录像在摄像头上限处停止"]),
    ("al.pb.rotation", ["Oldest recordings deleted for space", "Registrazioni più vecchie eliminate per spazio", "Старые записи удалены ради места", "为空间删除了最早的录像"]),
    ("al.pb.limit_reached", ["Recording stopped at its limit", "Registrazione ferma al limite", "Запись остановлена на пределе", "录像已在上限处停止"]),
];

/// The texts of V1 (cameras, wizard, camera page, settings): key → [en, it, ru, zh-CN]. One row
/// per key, so no language can miss one.
pub const V1: &[(&str, [&str; 4])] = &[
    ("yes", ["Yes", "Sì", "Да", "是"]),
    ("no", ["No", "No", "Нет", "否"]),
    ("on", ["On", "Attivo", "Вкл.", "开"]),
    ("off", ["Off", "Disattivo", "Выкл.", "关"]),
    ("cancel", ["Cancel", "Annulla", "Отмена", "取消"]),
    ("save", ["Save", "Salva", "Сохранить", "保存"]),
    ("saving", ["Saving…", "Salvataggio…", "Сохранение…", "正在保存…"]),
    ("saved", ["Saved", "Salvato", "Сохранено", "已保存"]),
    ("reset", ["Reset", "Reimposta", "Сбросить", "重置"]),
    ("remove", ["Remove", "Rimuovi", "Убрать", "移除"]),
    ("fps", ["{n} fps", "{n} fps", "{n} к/с", "{n} 帧/秒"]),
    // health and states
    ("health.off", ["Off", "Spenta", "Выключена", "已关闭"]),
    ("health.ok", ["Healthy", "Regolare", "Исправна", "正常"]),
    ("health.connecting", ["Connecting…", "Collegamento in corso…", "Подключение…", "正在连接…"]),
    ("tech.details", ["Technical details", "Dettagli tecnici", "Технические подробности", "技术详情"]),
    ("health.warning", ["Warning", "Avviso", "Предупреждение", "警告"]),
    ("health.error", ["Error", "Errore", "Ошибка", "错误"]),
    ("state.disabled", ["Disabled", "Disattivata", "Отключена", "已停用"]),
    ("state.connecting", ["Connecting", "Connessione in corso", "Подключение", "正在连接"]),
    ("state.online", ["Online", "In linea", "В сети", "在线"]),
    ("state.offline", ["Offline", "Non raggiungibile", "Не в сети", "离线"]),
    // request errors
    ("err.network", ["No answer from the NAS. Check the connection and try again.", "Nessuna risposta dal NAS. Controlla la connessione e riprova.", "Нет ответа от NAS. Проверьте подключение и повторите попытку.", "NAS 没有响应。请检查连接后重试。"]),
    ("err.not_yet", ["This part of Surveillance is not available yet in the installed version of the plugin.", "Questa parte di Videosorveglianza non è ancora disponibile nella versione installata del plugin.", "Эта часть «Видеонаблюдения» пока недоступна в установленной версии плагина.", "已安装的插件版本尚未提供视频监控的这一部分。"]),
    ("err.forbidden", ["You do not have the permission for this.", "Non hai il permesso per farlo.", "У вас нет прав на это действие.", "您没有执行此操作的权限。"]),
    ("err.not_found", ["This camera does not exist or you have no permission on it.", "Questa telecamera non esiste o non hai permessi su di essa.", "Эта камера не существует, или у вас нет прав на неё.", "此摄像头不存在，或您没有它的权限。"]),
    ("err.bad_request", ["The NAS refused these values.", "Il NAS ha rifiutato questi valori.", "NAS отклонил эти значения.", "NAS 拒绝了这些值。"]),
    ("err.conflict", ["Something changed meanwhile. Reload and try again.", "Nel frattempo qualcosa è cambiato. Ricarica e riprova.", "Тем временем что-то изменилось. Обновите страницу и повторите попытку.", "期间有内容发生了变化。请重新加载后重试。"]),
    ("err.backend", ["The NAS service behind Surveillance is not answering.", "Il servizio del NAS su cui si basa Videosorveglianza non risponde.", "Служба NAS, на которой работает «Видеонаблюдение», не отвечает.", "视频监控所依赖的 NAS 服务没有响应。"]),
    ("err.unauth", ["Your session is over. Sign in again.", "La sessione è scaduta. Accedi di nuovo.", "Сеанс завершён. Войдите снова.", "会话已结束。请重新登录。"]),
    ("err.other", ["Something went wrong.", "Qualcosa è andato storto.", "Что-то пошло не так.", "出现了问题。"]),
    // camera errors
    ("camerr.unreachable", ["The camera does not answer at this address and port.", "La telecamera non risponde a questo indirizzo e porta.", "Камера не отвечает по этому адресу и порту.", "摄像头在此地址和端口上没有响应。"]),
    ("camerr.timeout", ["The camera answered, then stopped responding.", "La telecamera ha risposto, poi ha smesso di rispondere.", "Камера ответила, а затем перестала отвечать.", "摄像头有响应，随后停止了响应。"]),
    // the clock hint: Home Assistant's onvif strings.json (reauth_confirm) — some cameras refuse
    // WS-UsernameToken sign-ins when their clock is off by more than about 5 s
    ("camerr.bad_credentials", ["The camera refused the user name or password. If they are right, check the camera's clock: some cameras refuse sign-ins when it is off by more than a few seconds.", "La telecamera ha rifiutato il nome utente o la password. Se sono giusti, controlla l'orologio della telecamera: alcune rifiutano l'accesso se è sfasato di più di qualche secondo.", "Камера отклонила имя пользователя или пароль. Если они верны, проверьте часы камеры: некоторые камеры отклоняют вход, если часы расходятся больше чем на несколько секунд.", "摄像头拒绝了用户名或密码。如果它们正确，请检查摄像头的时钟：部分摄像头在时钟偏差超过几秒时会拒绝登录。"]),
    ("camerr.locked_out", ["Sign-in attempts are paused after repeated refusals, or the camera locked the account.", "I tentativi di accesso sono sospesi dopo ripetuti rifiuti, oppure la telecamera ha bloccato l'account.", "Попытки входа приостановлены после повторных отказов, или камера заблокировала учётную запись.", "多次被拒后已暂停登录尝试，或摄像头锁定了该帐户。"]),
    ("camerr.certificate_changed", ["The camera's HTTPS certificate is not the one seen before.", "Il certificato HTTPS della telecamera non è quello visto in precedenza.", "HTTPS-сертификат камеры отличается от полученного ранее.", "摄像头的 HTTPS 证书与之前的不同。"]),
    ("camerr.no_credentials", ["No user name and password are stored for this camera.", "Per questa telecamera non sono memorizzati nome utente e password.", "Для этой камеры не сохранены имя пользователя и пароль.", "此摄像头没有保存用户名和密码。"]),
    ("camerr.unsupported", ["The camera does not offer what was asked. If it should, check the ports (ONVIF often answers on its own port).", "La telecamera non offre ciò che è stato chiesto. Se dovrebbe, controlla le porte (ONVIF risponde spesso su una porta sua).", "Камера не поддерживает запрошенное. Если должна, проверьте порты (ONVIF часто отвечает на отдельном порту).", "摄像头不提供所请求的功能。如果应当支持，请检查端口（ONVIF 常使用单独的端口）。"]),
    ("camerr.protocol", ["The camera sent an answer that could not be read.", "La telecamera ha inviato una risposta illeggibile.", "Камера прислала ответ, который не удалось прочитать.", "摄像头发送了无法读取的响应。"]),
    // event drivers, sources, kinds, protocols, streams
    ("drv.auto", ["Not chosen yet", "Non ancora scelta", "Ещё не выбран", "尚未选择"]),
    ("drv.isapi", ["Camera event stream", "Flusso eventi della telecamera", "Поток событий камеры", "摄像头事件流"]),
    ("drv.onvif_pull", ["ONVIF subscription", "Sottoscrizione ONVIF", "Подписка ONVIF", "ONVIF 订阅"]),
    ("drv.onvif_push", ["ONVIF notifications to the NAS", "Notifiche ONVIF al NAS", "Уведомления ONVIF на NAS", "发送到 NAS 的 ONVIF 通知"]),
    ("drv.http_push", ["HTTP notifications to the NAS", "Notifiche HTTP al NAS", "HTTP-уведомления на NAS", "发送到 NAS 的 HTTP 通知"]),
    ("drv.foscam_poll", ["State read every second", "Stato letto ogni secondo", "Опрос состояния каждую секунду", "每秒读取状态"]),
    ("drv.nas_motion", ["Motion found by the NAS", "Movimento rilevato dal NAS", "Движение, обнаруженное NAS", "由 NAS 检测运动"]),
    ("drv.none", ["No events", "Nessun evento", "Без событий", "无事件"]),
    ("src.auto", ["Automatic", "Automatica", "Автоматически", "自动"]),
    ("src.vendor_stream", ["Camera event stream", "Flusso eventi della telecamera", "Поток событий камеры", "摄像头事件流"]),
    ("src.onvif_pullpoint", ["ONVIF subscription", "Sottoscrizione ONVIF", "Подписка ONVIF", "ONVIF 订阅"]),
    ("src.push", ["The camera pushes to the NAS", "La telecamera invia al NAS", "Камера отправляет на NAS", "摄像头推送到 NAS"]),
    ("src.polling", ["Polling every second", "Interrogazione ogni secondo", "Опрос каждую секунду", "每秒轮询"]),
    ("src.nas_motion", ["Motion found by the NAS", "Movimento rilevato dal NAS", "Движение, обнаруженное NAS", "由 NAS 检测运动"]),
    ("src.none", ["None (continuous or manual recording only)", "Nessuna (solo registrazione continua o manuale)", "Нет (только непрерывная или ручная запись)", "无（仅连续或手动录像）"]),
    ("kind.motion", ["Motion", "Movimento", "Движение", "移动侦测"]),
    ("kind.pir", ["PIR sensor", "Sensore PIR", "ИК-датчик (PIR)", "PIR 传感器"]),
    ("kind.line", ["Line crossing", "Attraversamento linea", "Пересечение линии", "越线"]),
    ("kind.field", ["Intrusion", "Intrusione", "Вторжение", "区域入侵"]),
    ("kind.tamper", ["Tampering", "Manomissione", "Саботаж", "遮挡破坏"]),
    ("kind.io", ["Digital input", "Ingresso digitale", "Цифровой вход", "数字输入"]),
    ("kind.video_loss", ["Video loss", "Perdita video", "Потеря видео", "视频丢失"]),
    ("kind.other", ["Other", "Altro", "Другое", "其他"]),
    ("ctl.onvif", ["ONVIF", "ONVIF", "ONVIF", "ONVIF"]),
    ("ctl.isapi", ["Camera HTTP API (ISAPI)", "API HTTP della telecamera (ISAPI)", "HTTP API камеры (ISAPI)", "摄像头 HTTP API（ISAPI）"]),
    ("ctl.foscam", ["Camera CGI", "CGI della telecamera", "CGI камеры", "摄像头 CGI"]),
    ("ctl.none", ["Streams typed by hand", "Flussi inseriti a mano", "Потоки, заданные вручную", "手动输入的视频流"]),
    ("role.main", ["Main stream", "Flusso principale", "Основной поток", "主码流"]),
    ("role.sub", ["Sub stream", "Flusso secondario", "Дополнительный поток", "子码流"]),
    // the list
    ("cams.lead", ["Each camera with its health: whether it is connected and its events arrive.", "Ogni telecamera con il suo stato: se è collegata e se i suoi eventi arrivano.", "Каждая камера и её состояние: подключена ли она и приходят ли события.", "每个摄像头及其健康状态：是否已连接、事件是否到达。"]),
    ("cams.add", ["Add camera", "Aggiungi telecamera", "Добавить камеру", "添加摄像头"]),
    ("cams.empty.admin", ["Add the first one with “Add camera”: the NAS can search the network for it.", "Aggiungi la prima con «Aggiungi telecamera»: il NAS può cercarla in rete.", "Добавьте первую кнопкой «Добавить камеру»: NAS может найти её в сети.", "使用“添加摄像头”添加第一个：NAS 可以在网络中搜索它。"]),
    ("cams.empty.user", ["An administrator adds cameras and gives you permissions on them.", "Un amministratore aggiunge le telecamere e ti assegna i permessi.", "Камеры добавляет администратор и выдаёт вам права на них.", "管理员添加摄像头并为您分配权限。"]),
    ("cams.events.disabled", ["Disabled: the NAS does not contact it", "Disattivata: il NAS non la contatta", "Отключена: NAS к ней не обращается", "已停用：NAS 不与其通信"]),
    ("cams.events.arriving", ["Events arriving", "Eventi in arrivo", "События приходят", "事件正常到达"]),
    ("cams.events.not_arriving", ["Events not arriving", "Eventi non in arrivo", "События не приходят", "事件未到达"]),
    ("cams.events.listening", ["Listening", "In ascolto", "Ожидание событий", "正在监听"]),
    ("cams.events.connecting", ["Connecting…", "Collegamento in corso…", "Подключение…", "正在连接…"]),
    ("cams.events.last", ["last event {time}", "ultimo evento {time}", "последнее событие {time}", "最近事件 {time}"]),
    ("cams.events.none_yet", ["no event yet", "ancora nessun evento", "событий пока нет", "尚无事件"]),
    ("cams.events.join", ["{a} · {b}", "{a} · {b}", "{a} · {b}", "{a} · {b}"]),
    // live (stills until the video of V3)
    ("live.note", ["Stills refresh every few seconds; live video is coming in a future version.", "Fermo immagine aggiornato ogni pochi secondi: il video dal vivo arriva con una prossima versione.", "Кадры обновляются каждые несколько секунд, а живое видео появится в одной из следующих версий.", "画面每隔几秒刷新一次，实时视频将在后续版本中推出。"]),
    ("live.unavailable", ["Still not available", "Fermo immagine non disponibile", "Кадр недоступен", "画面暂不可用"]),
    ("live.empty.admin", ["No cameras", "Nessuna telecamera", "Камер нет", "没有摄像头"]),
    ("live.empty.admin.text", ["Add a camera to see a still from it here.", "Aggiungi una telecamera per vederne qui il fermo immagine.", "Добавьте камеру, чтобы видеть здесь её кадр.", "添加摄像头后，这里会显示它的画面。"]),
    ("live.empty.user", ["No cameras visible to you", "Nessuna telecamera visibile per te", "Нет камер, доступных вам", "没有您可查看的摄像头"]),
    // timeline and events (with the next version)
    ("soon.timeline.title", ["Recordings are coming in the next version", "Le registrazioni arrivano con la prossima versione", "Записи появятся в следующей версии", "录像将在下一版本中推出"]),
    ("soon.timeline.text", ["This version does not record yet. Each camera's recordings on a timeline come next; for now, Live shows a still from every camera.", "Questa versione non registra ancora. La cronologia delle registrazioni di ogni telecamera arriva con la prossima; per ora Dal vivo mostra un fermo immagine di ogni telecamera.", "Эта версия ещё не ведёт запись. Хронология записей каждой камеры появится в следующей, а пока в разделе «Онлайн» виден кадр с каждой камеры.", "此版本尚不录像。每个摄像头的录像时间线将在下一版本中推出；目前可在“实时”中查看每个摄像头的画面。"]),
    ("soon.events.title", ["The event history is coming in the next version", "Lo storico degli eventi arriva con la prossima versione", "История событий появится в следующей версии", "事件历史将在下一版本中推出"]),
    ("soon.events.text", ["Events are not kept yet. To check that a camera's events arrive, open its page under Cameras.", "Gli eventi non vengono ancora conservati. Per controllare che arrivino gli eventi di una telecamera, apri la sua pagina in Telecamere.", "События пока не сохраняются. Чтобы проверить, приходят ли события камеры, откройте её страницу в разделе «Камеры».", "事件尚未保存。要检查摄像头的事件是否到达，请在“摄像头”中打开它的页面。"]),
    // the add wizard
    ("wiz.title", ["Add a camera", "Aggiungi una telecamera", "Добавление камеры", "添加新摄像头"]),
    ("wiz.find", ["Find the camera", "Trova la telecamera", "Найдите камеру", "查找摄像头"]),
    ("wiz.find.text", ["Search the local network, or type the camera's address.", "Cerca nella rete locale oppure scrivi l'indirizzo della telecamera.", "Выполните поиск в локальной сети или введите адрес камеры.", "搜索本地网络，或输入摄像头的地址。"]),
    ("wiz.scan", ["Search the network", "Cerca in rete", "Искать в сети", "搜索网络"]),
    ("wiz.scanning", ["Searching…", "Ricerca…", "Поиск…", "正在搜索…"]),
    ("wiz.found", ["Cameras found", "Telecamere trovate", "Найденные камеры", "找到的摄像头"]),
    ("wiz.found.none", ["No camera answered. Cameras with ONVIF turned off do not answer: type the address below.", "Nessuna telecamera ha risposto. Quelle con ONVIF disattivato non rispondono: scrivi l'indirizzo qui sotto.", "Ни одна камера не ответила. Камеры с выключенным ONVIF не отвечают: введите адрес ниже.", "没有摄像头响应。关闭了 ONVIF 的摄像头不会响应：请在下方输入地址。"]),
    ("wiz.found.added", ["Already added", "Già aggiunta", "Уже добавлена", "已添加"]),
    ("wiz.found.use", ["Use {name}", "Usa {name}", "Использовать {name}", "使用 {name}"]),
    ("wiz.via.unicast", ["direct answer", "risposta diretta", "прямой ответ", "直接响应"]),
    ("wiz.host", ["Address", "Indirizzo", "Адрес", "地址"]),
    ("wiz.host.help", ["IP address or host name, as the NAS reaches it.", "Indirizzo IP o nome host, come lo raggiunge il NAS.", "IP-адрес или имя хоста, по которому NAS обращается к камере.", "NAS 访问摄像头所用的 IP 地址或主机名。"]),
    ("wiz.http_port", ["HTTP port", "Porta HTTP", "HTTP-порт", "HTTP 端口"]),
    ("wiz.more_ports", ["Other ports", "Altre porte", "Другие порты", "其他端口"]),
    ("wiz.onvif_port", ["ONVIF port", "Porta ONVIF", "Порт ONVIF", "ONVIF 端口"]),
    ("wiz.onvif_port.help", ["Only when it is not the HTTP port; often 80, 888, 2020 or 8080.", "Solo se diversa dalla porta HTTP; spesso 80, 888, 2020 o 8080.", "Только если он отличается от HTTP-порта; часто 80, 888, 2020 или 8080.", "仅当与 HTTP 端口不同时填写；常见为 80、888、2020 或 8080。"]),
    ("wiz.onvif_path", ["ONVIF service path", "Percorso del servizio ONVIF", "Путь службы ONVIF", "ONVIF 服务路径"]),
    ("wiz.onvif_path.help", ["Empty: /onvif/device_service.", "Vuoto: /onvif/device_service.", "Пусто: /onvif/device_service.", "留空：/onvif/device_service。"]),
    ("wiz.rtsp_port", ["RTSP port", "Porta RTSP", "RTSP-порт", "RTSP 端口"]),
    ("wiz.rtsp_port.help", ["Empty: read from the camera (554 until then).", "Vuoto: letta dalla telecamera (554 fino ad allora).", "Пусто: считывается с камеры (до этого 554).", "留空：从摄像头读取（在此之前使用 554）。"]),
    ("wiz.https_port", ["HTTPS port", "Porta HTTPS", "HTTPS-порт", "HTTPS 端口"]),
    ("wiz.https_port.help", ["When set, used instead of HTTP; the certificate is remembered at the first connection.", "Se indicata, si usa al posto di HTTP; il certificato viene memorizzato alla prima connessione.", "Если указан, используется вместо HTTP; сертификат запоминается при первом подключении.", "填写后将代替 HTTP 使用；首次连接时记住证书。"]),
    ("wiz.signin", ["Sign in to the camera", "Accedi alla telecamera", "Вход в камеру", "登录摄像头"]),
    ("wiz.signin.text", ["The camera's own user name and password. The password is kept encrypted by the NAS and never shown again.", "Nome utente e password della telecamera. La password viene custodita cifrata dal NAS e non viene più mostrata.", "Имя пользователя и пароль самой камеры. Пароль хранится на NAS в зашифрованном виде и больше не показывается.", "摄像头自身的用户名和密码。密码由 NAS 加密保存，之后不再显示。"]),
    ("wiz.user", ["User name", "Nome utente", "Имя пользователя", "用户名"]),
    ("wiz.pass", ["Password", "Password", "Пароль", "密码"]),
    ("wiz.test", ["Test connection", "Prova la connessione", "Проверить подключение", "测试连接"]),
    ("wiz.testing", ["Testing…", "Prova in corso…", "Проверка…", "正在测试…"]),
    ("wiz.test_ok", ["The camera answered and accepted the sign-in.", "La telecamera ha risposto e ha accettato l'accesso.", "Камера ответила и приняла вход.", "摄像头已响应并接受登录。"]),
    ("wiz.firmware", ["(firmware {v})", "(firmware {v})", "(прошивка {v})", "（固件 {v}）"]),
    ("wiz.protocols", ["Protocols", "Protocolli", "Протоколы", "协议"]),
    ("wiz.streams_found", ["Streams found", "Flussi trovati", "Найдено потоков", "找到的视频流"]),
    ("wiz.snapshot", ["Still image", "Fermo immagine", "Снимок", "抓图"]),
    ("wiz.clock", ["{v} from the NAS clock", "{v} rispetto all'orologio del NAS", "{v} относительно часов NAS", "与 NAS 时钟相差 {v}"]),
    ("wiz.choose", ["Choose streams and events", "Scegli flussi ed eventi", "Выберите потоки и события", "选择视频流和事件"]),
    ("wiz.name", ["Name", "Nome", "Название", "名称"]),
    ("wiz.no_streams", ["The camera reported no video streams.", "La telecamera non ha indicato flussi video.", "Камера не сообщила о видеопотоках.", "摄像头未报告任何视频流。"]),
    ("wiz.main", ["Recorded stream", "Flusso registrato", "Записываемый поток", "录制的视频流"]),
    ("wiz.main.help", ["The full-quality stream, recorded on events.", "Il flusso a piena qualità, registrato sugli eventi.", "Поток в полном качестве, записывается по событиям.", "全画质视频流，在事件发生时录制。"]),
    ("wiz.sub", ["Light stream", "Flusso leggero", "Облегчённый поток", "轻量视频流"]),
    ("wiz.sub.help", ["Used for the live grid and phones.", "Usato per la griglia dal vivo e per i telefoni.", "Используется для сетки онлайн-просмотра и телефонов.", "用于实时画面网格和手机。"]),
    ("wiz.sub.none", ["None", "Nessuno", "Нет", "无"]),
    ("wiz.events", ["Event source", "Origine degli eventi", "Источник событий", "事件来源"]),
    ("wiz.src.auto", ["Automatic (recommended: {src})", "Automatica (consigliata: {src})", "Автоматически (рекомендуется: {src})", "自动（推荐：{src}）"]),
    ("wiz.src.kinds", ["{src}: {kinds}", "{src}: {kinds}", "{src}: {kinds}", "{src}：{kinds}"]),
    ("wiz.no_events", ["The camera offers no event source: recording on events will not work, only continuous recording.", "La telecamera non offre un'origine degli eventi: la registrazione sugli eventi non funzionerà, solo quella continua.", "Камера не предоставляет источник событий: запись по событиям работать не будет, только непрерывная.", "摄像头不提供事件来源：事件录像无法工作，只能连续录像。"]),
    ("wiz.enable", ["Use the camera now", "Usa subito la telecamera", "Сразу начать использовать камеру", "立即使用此摄像头"]),
    ("wiz.after", ["After saving, the camera's page opens: run the walk test there to see its events arrive.", "Dopo il salvataggio si apre la pagina della telecamera: lì avvia la prova di passaggio per vedere arrivare gli eventi.", "После сохранения откроется страница камеры: запустите там тест прохода, чтобы увидеть поступающие события.", "保存后将打开摄像头页面：在那里运行走动测试，查看事件到达。"]),
    ("wiz.save", ["Save camera", "Salva la telecamera", "Сохранить камеру", "保存摄像头"]),
    ("wiz.half_saved", ["The camera was saved, but its user name and password were not stored.", "La telecamera è stata salvata, ma nome utente e password non sono stati memorizzati.", "Камера сохранена, но имя пользователя и пароль не сохранены.", "摄像头已保存，但用户名和密码未能保存。"]),
    ("wiz.open_camera", ["Open the camera's page", "Apri la pagina della telecamera", "Открыть страницу камеры", "打开摄像头页面"]),
    ("wiz.err.host", ["Type the camera's address.", "Scrivi l'indirizzo della telecamera.", "Введите адрес камеры.", "请输入摄像头地址。"]),
    ("wiz.err.port", ["A port is a number from 1 to 65535.", "Una porta è un numero da 1 a 65535.", "Порт — это число от 1 до 65535.", "端口是 1 到 65535 之间的数字。"]),
    ("wiz.err.name", ["Give the camera a name.", "Dai un nome alla telecamera.", "Задайте название камеры.", "请为摄像头命名。"]),
    ("wiz.err.name_long", ["A name has at most 64 characters.", "Un nome ha al massimo 64 caratteri.", "Название — не более 64 символов.", "名称最多 64 个字符。"]),
    ("wiz.err.name_taken", ["Another camera already has this name.", "Un'altra telecamera ha già questo nome.", "Другая камера уже носит это название.", "已有其他摄像头使用此名称。"]),
    // Frigate's wizard: "Some cameras may require a dedicated ONVIF username/password instead of
    // the standard admin user" (views/settings.json, cameraWizard.step1.useDigestAuthDescription)
    ("wiz.user.help", ["Some cameras need a separate ONVIF user, created in their web page.", "Alcune telecamere richiedono un utente ONVIF separato, da creare nella loro pagina web.", "Некоторым камерам нужен отдельный пользователь ONVIF, созданный на их веб-странице.", "部分摄像头需要在其网页中单独创建 ONVIF 用户。"]),
    // D-SV-H265 (Home Assistant's onvif aborts with `no_h264`; rynas records H.265 as is)
    ("wiz.h265", ["This stream is H.265: it is recorded as it is; browsers that cannot play it show the light stream.", "Questo flusso è H.265: viene registrato così com'è; i browser che non lo riproducono mostrano il flusso leggero.", "Этот поток в формате H.265: он записывается как есть; браузеры, которые не могут его воспроизвести, показывают облегчённый поток.", "此视频流为 H.265：按原样录制；无法播放它的浏览器将显示轻量视频流。"]),
    ("wiz.tip", ["Tip: cameras usually need ONVIF turned on (with its own user) in their web page before the NAS can find and read them.", "Suggerimento: di solito nella pagina web della telecamera va attivato ONVIF (con un utente apposito) perché il NAS possa trovarla e leggerla.", "Совет: обычно на веб-странице камеры нужно включить ONVIF (с отдельным пользователем), чтобы NAS мог найти и прочитать её.", "提示：通常需要先在摄像头网页中启用 ONVIF（并设置其用户），NAS 才能找到并读取它。"]),
    // the camera's page
    ("cam.added", ["Camera added. Run the walk test below to check that its events arrive.", "Telecamera aggiunta. Avvia la prova di passaggio qui sotto per controllare che gli eventi arrivino.", "Камера добавлена. Запустите тест прохода ниже, чтобы проверить поступление событий.", "摄像头已添加。运行下方的走动测试，检查事件是否到达。"]),
    ("cam.health", ["Health", "Funzionamento", "Работа", "健康状态"]),
    ("cam.state", ["State", "Stato", "Состояние", "状态"]),
    ("cam.connection", ["Connection", "Connessione", "Соединение", "连接"]),
    ("cam.connected", ["Connected", "Collegata", "Подключена", "已连接"]),
    ("cam.not_connected", ["Not connected", "Non collegata", "Не подключена", "未连接"]),
    ("cam.event_source", ["Event source in use", "Origine eventi in uso", "Используемый источник событий", "当前事件来源"]),
    ("cam.last_event", ["Last event", "Ultimo evento", "Последнее событие", "最近事件"]),
    ("cam.none_yet", ["None yet", "Ancora nessuno", "Пока нет", "暂无"]),
    ("cam.last_recording", ["Last recording", "Ultima registrazione", "Последняя запись", "最近录像"]),
    ("cam.clock", ["Camera clock", "Orologio della telecamera", "Часы камеры", "摄像头时钟"]),
    ("cam.clock.ahead", ["{v} ahead", "{v} avanti", "спешат на {v}", "快 {v}"]),
    ("cam.clock.behind", ["{v} behind", "{v} indietro", "отстают на {v}", "慢 {v}"]),
    ("cam.quiet", ["No events for longer than usual: check the camera's motion detection.", "Nessun evento da più tempo del solito: controlla il rilevamento del movimento della telecamera.", "Событий нет дольше обычного: проверьте детектор движения камеры.", "无事件的时间比平常更长：请检查摄像头的移动侦测。"]),
    ("cam.quiet.usual", ["No events for longer than usual (usually at most {gap}): check the camera's motion detection.", "Nessun evento da più tempo del solito (di solito al massimo {gap}): controlla il rilevamento del movimento della telecamera.", "Событий нет дольше обычного (обычно не более {gap}): проверьте детектор движения камеры.", "无事件的时间比平常更长（通常最多 {gap}）：请检查摄像头的移动侦测。"]),
    ("cam.lost", ["Events may have been lost since {time}: the event source was down.", "Possibili eventi persi da {time}: l'origine degli eventi non era attiva.", "С {time} события могли быть потеряны: источник событий не работал.", "自 {time} 起可能丢失了事件：事件来源中断。"]),
    ("cam.gop", ["key frame every {v}", "fotogramma chiave ogni {v}", "ключевой кадр каждые {v}", "关键帧间隔 {v}"]),
    ("cam.findings", ["Camera setup", "Configurazione della telecamera", "Настройка камеры", "摄像头设置检查"]),
    ("cam.findings.text", ["What the NAS read from the camera's own settings. Nothing is changed on the camera.", "Ciò che il NAS ha letto dalle impostazioni della telecamera. Sulla telecamera non viene cambiato nulla.", "Что NAS прочитал в настройках самой камеры. На камере ничего не меняется.", "NAS 从摄像头自身设置中读取的内容。不会修改摄像头上的任何设置。"]),
    ("cam.connecting.text", ["The NAS is reaching the camera for the first time; this takes a few seconds.", "Il NAS sta contattando la telecamera per la prima volta; ci vuole qualche secondo.", "NAS впервые связывается с камерой; это займёт несколько секунд.", "NAS 正在首次连接摄像头，需要几秒钟。"]),
    ("cam.findings.unread", ["Not read yet: the camera is not connected.", "Impostazioni non ancora lette: la telecamera non è collegata.", "Ещё не прочитано: камера не подключена.", "尚未读取：摄像头未连接。"]),
    ("cam.check", ["Check again", "Verifica di nuovo", "Проверить снова", "重新检查"]),
    ("cam.checking", ["Checking…", "Verifica…", "Проверка…", "正在检查…"]),
    ("cam.checked", ["Checked {time}", "Verificata il {time}", "Проверено {time}", "检查于 {time}"]),
    ("cam.findings.never", ["Not checked yet.", "Non ancora verificata.", "Ещё не проверялась.", "尚未检查。"]),
    ("cam.check.first", ["Check", "Verifica", "Проверить", "检查"]),
    ("cam.settings", ["Settings of this camera", "Impostazioni di questa telecamera", "Настройки этой камеры", "此摄像头的设置"]),
    ("cam.settings.text", ["Each value follows the global settings until you set one here.", "Ogni valore segue le impostazioni generali finché non ne imposti uno qui.", "Каждое значение берётся из общих настроек, пока вы не зададите его здесь.", "每个值都沿用全局设置，除非您在此处设置。"]),
    ("cam.globals_failed", ["The global settings could not be read: the defaults shown are the built-in ones.", "Impossibile leggere le impostazioni generali: i valori predefiniti mostrati sono quelli di fabbrica.", "Не удалось прочитать общие настройки: показаны встроенные значения по умолчанию.", "无法读取全局设置：显示的是内置默认值。"]),
    ("cam.src.now", ["In use now: {src}", "In uso ora: {src}", "Сейчас используется: {src}", "当前使用：{src}"]),
    ("cam.enabled", ["Camera enabled", "Telecamera attiva", "Камера включена", "摄像头已启用"]),
    ("cam.details", ["Details", "Dettagli", "Сведения", "详细信息"]),
    ("cam.model", ["Model", "Modello", "Модель", "型号"]),
    ("cam.firmware", ["Firmware", "Firmware", "Прошивка", "固件"]),
    ("cam.address", ["Address", "Indirizzo", "Адрес", "地址"]),
    ("cam.control", ["Read through", "Letta tramite", "Чтение через", "读取方式"]),
    ("cam.events_chosen", ["Event source chosen", "Origine eventi scelta", "Выбранный источник событий", "所选事件来源"]),
    ("cam.credentials", ["Credentials stored", "Credenziali memorizzate", "Учётные данные сохранены", "已保存凭据"]),
    ("cam.tls_pin", ["Certificate fingerprint", "Impronta del certificato", "Отпечаток сертификата", "证书指纹"]),
    ("cam.remove", ["Remove camera", "Rimuovi la telecamera", "Убрать камеру", "移除摄像头"]),
    ("cam.rtsp", ["RTSP port in use", "Porta RTSP in uso", "Используемый RTSP-порт", "正在使用的 RTSP 端口"]),
    ("cam.rtsp.detected", ["read from the camera", "letta dalla telecamera", "считан с камеры", "从摄像头读取"]),
    ("cam.rtsp.manual", ["set by hand", "impostata a mano", "задан вручную", "手动设置"]),
    ("cam.rtsp.default", ["default, until the NAS reads the camera's own", "predefinita, finché il NAS non legge quella della telecamera", "по умолчанию, пока NAS не считает порт камеры", "默认值，直到 NAS 读取摄像头自己的端口"]),
    ("cam.where", ["Address and streams", "Indirizzo e flussi", "Адрес и потоки", "地址和视频流"]),
    ("cam.where.text", ["Change them here when the camera moves or its streams change; no need to add it again.", "Cambiali qui quando la telecamera cambia indirizzo o flussi; non serve aggiungerla di nuovo.", "Меняйте их здесь, если у камеры сменился адрес или потоки; добавлять её заново не нужно.", "当摄像头地址或视频流变化时在此修改，无需重新添加。"]),
    ("cam.where.repass", ["A new address needs the password again: the NAS forgets the credentials of the old one.", "Con un nuovo indirizzo serve di nuovo la password: il NAS dimentica le credenziali di quello vecchio.", "Для нового адреса нужно снова ввести пароль: NAS забывает учётные данные старого.", "新地址需要重新输入密码：NAS 会忘记旧地址的凭据。"]),
    ("cam.where.need_pass", ["Enter the camera's user name and password to save the new address.", "Inserisci nome utente e password della telecamera per salvare il nuovo indirizzo.", "Введите имя пользователя и пароль камеры, чтобы сохранить новый адрес.", "请输入摄像头的用户名和密码以保存新地址。"]),
    ("cam.where.pass_failed", ["The address is saved, but the password was not: save again.", "L'indirizzo è salvato, la password no: salva di nuovo.", "Адрес сохранён, а пароль нет: сохраните ещё раз.", "地址已保存，但密码未保存：请再次保存。"]),
    ("cam.reprobe", ["Read the camera again", "Rileggi la telecamera", "Прочитать камеру заново", "重新读取摄像头"]),
    ("cam.snapshot", ["Still image from {name}", "Fermo immagine di {name}", "Снимок с камеры {name}", "{name} 的抓图"]),
    ("cam.remove.title", ["Remove camera {name}?", "Rimuovere la telecamera {name}?", "Убрать камеру {name}?", "移除摄像头 {name}？"]),
    ("cam.remove.text", ["Its settings, events and stored credentials go; recordings stay until retention removes them.", "Spariscono impostazioni, eventi e credenziali memorizzate; le registrazioni restano finché la conservazione non le elimina.", "Её настройки, события и сохранённые учётные данные удаляются; записи остаются, пока их не удалит политика хранения.", "其设置、事件和保存的凭据将被删除；录像会保留，直到按保留策略删除。"]),
    ("cam.remove.do", ["Remove", "Rimuovi", "Убрать", "移除"]),
    // walk test
    ("walk.title", ["Walk test", "Prova di passaggio", "Тест прохода", "走动测试"]),
    ("walk.text", ["Start the test, then walk in front of the camera: each event appears here as it arrives, with what the camera sent.", "Avvia la prova, poi passa davanti alla telecamera: ogni evento compare qui appena arriva, con ciò che la telecamera ha inviato.", "Запустите тест и пройдите перед камерой: каждое событие появится здесь сразу, вместе с тем, что прислала камера.", "开始测试，然后在摄像头前走动：每个事件到达时都会显示在这里，并附上摄像头发送的内容。"]),
    ("walk.start", ["Start walk test", "Avvia la prova", "Начать тест", "开始测试"]),
    ("walk.stop", ["Stop", "Ferma", "Остановить", "停止"]),
    ("walk.listening", ["Listening: {time} left", "In ascolto: mancano {time}", "Ожидание событий: осталось {time}", "正在监听：剩余 {time}"]),
    ("walk.ended", ["Test of {time}", "Prova del {time}", "Тест от {time}", "{time} 的测试"]),
    ("walk.seen", ["Seen:", "Visti:", "Получено:", "已收到："]),
    ("walk.waiting", ["No event yet: move in front of the camera.", "Ancora nessun evento: muoviti davanti alla telecamera.", "Событий пока нет: подвигайтесь перед камерой.", "尚无事件：请在摄像头前移动。"]),
    ("walk.none", ["No event arrived during the test.", "Durante la prova non è arrivato nessun evento.", "Во время теста событий не было.", "测试期间没有事件到达。"]),
    ("walk.events", ["Events received", "Eventi ricevuti", "Полученные события", "收到的事件"]),
    ("walk.ev.start", ["{kind} started", "{kind}: inizio", "{kind}: начало", "{kind} 开始"]),
    ("walk.ev.end", ["{kind} ended", "{kind}: fine", "{kind}: конец", "{kind} 结束"]),
    ("walk.raw", ["What the camera sent", "Ciò che ha inviato la telecamera", "Что прислала камера", "摄像头发送的内容"]),
    // setup findings
    ("find.none", ["No problems found.", "Nessun problema trovato.", "Проблем не найдено.", "未发现问题。"]),
    ("find.level.info", ["Notice", "Informazione", "Информация", "信息"]),
    ("find.level.warning", ["Warning", "Avviso", "Предупреждение", "警告"]),
    ("find.level.error", ["Error", "Errore", "Ошибка", "错误"]),
    ("find.motion_off", ["Motion detection is off on the camera", "Il rilevamento del movimento è disattivato sulla telecamera", "На камере выключен детектор движения", "摄像头上的移动侦测已关闭"]),
    ("find.motion_off.text", ["The camera sends no motion events, so nothing is recorded on events. Turn motion detection on in the camera's web page.", "La telecamera non invia eventi di movimento, quindi non si registra nulla sugli eventi. Attiva il rilevamento del movimento nella pagina web della telecamera.", "Камера не отправляет события движения, поэтому запись по событиям не ведётся. Включите детектор движения на веб-странице камеры.", "摄像头不会发送移动事件，因此不会进行事件录像。请在摄像头网页中开启移动侦测。"]),
    ("find.empty_schedule", ["The detection schedule is empty", "La pianificazione del rilevamento è vuota", "Расписание детекции пустое", "侦测计划为空"]),
    ("find.empty_schedule.text", ["Motion detection is on but armed at no time. Set its schedule (arming time) in the camera's web page.", "Il rilevamento è attivo ma non è armato in nessun orario. Imposta la pianificazione (orari di attivazione) nella pagina web della telecamera.", "Детектор включён, но не активен ни в какое время. Задайте расписание (время охраны) на веб-странице камеры.", "移动侦测已开启但没有布防时间。请在摄像头网页中设置布防时间。"]),
    ("find.notify_center_off", ["“Notify surveillance center” is not ticked", "«Notifica al centro di sorveglianza» non è selezionato", "Не отмечено «Уведомлять центр наблюдения»", "未勾选“通知监控中心”"]),
    ("find.notify_center_off.text", ["The camera detects motion but keeps its event stream silent. Tick it in the linkage actions of motion detection.", "La telecamera rileva il movimento ma non lo invia nel suo flusso di eventi. Selezionalo nelle azioni collegate del rilevamento del movimento.", "Камера обнаруживает движение, но не передаёт его в поток событий. Отметьте этот пункт в действиях детектора движения.", "摄像头检测到移动，但事件流中不会发送。请在移动侦测的联动方式中勾选该项。"]),
    ("find.long_gop", ["Key frames are too far apart", "I fotogrammi chiave sono troppo distanti", "Ключевые кадры слишком редки", "关键帧间隔过长"]),
    ("find.long_gop.text", ["{stream}: a key frame arrives every {value}, longer than the pre-roll of {limit}, so recordings may start late. Set an I-frame interval of 1–2 seconds on the camera.", "{stream}: un fotogramma chiave ogni {value}, più del pre-evento di {limit}, quindi le registrazioni possono partire in ritardo. Imposta sulla telecamera un intervallo I-frame di 1–2 secondi.", "{stream}: ключевой кадр каждые {value}, дольше предзаписи {limit}, поэтому запись может начинаться с опозданием. Установите на камере интервал I-кадров 1–2 секунды.", "{stream}：每 {value} 一个关键帧，长于 {limit} 的预录时间，录像可能开始得较晚。请在摄像头上将 I 帧间隔设为 1–2 秒。"]),
    ("find.clock_offset", ["The camera clock is off", "L'orologio della telecamera non è preciso", "Часы камеры неточны", "摄像头时钟不准"]),
    ("find.clock_offset.text", ["It differs from the NAS by {value}. Recordings use the NAS time, but some cameras refuse sign-ins with a wrong clock: turn on NTP on the camera.", "Differisce dal NAS di {value}. Le registrazioni usano l'ora del NAS, ma alcune telecamere rifiutano l'accesso con l'orologio sbagliato: attiva NTP sulla telecamera.", "Расхождение с NAS — {value}. Записи используют время NAS, но некоторые камеры отклоняют вход при неверных часах: включите NTP на камере.", "与 NAS 相差 {value}。录像使用 NAS 时间，但部分摄像头在时钟错误时会拒绝登录：请在摄像头上开启 NTP。"]),
    ("find.no_event_source", ["No event source", "Nessuna origine degli eventi", "Нет источника событий", "没有事件来源"]),
    ("find.no_event_source.text", ["The camera offers no way to send events: only continuous or manual recording works.", "La telecamera non offre modi per inviare eventi: funziona solo la registrazione continua o manuale.", "Камера не умеет отправлять события: работает только непрерывная или ручная запись.", "摄像头无法发送事件：只能使用连续或手动录像。"]),
    ("find.no_sub_stream", ["No light stream", "Nessun flusso leggero", "Нет облегчённого потока", "没有轻量视频流"]),
    ("find.no_sub_stream.text", ["Live tiles and phones use the main stream, which needs more bandwidth. Turn on a second stream on the camera if it has one.", "Le anteprime dal vivo e i telefoni usano il flusso principale, che richiede più banda. Attiva un secondo flusso sulla telecamera, se lo ha.", "Плитки онлайн-просмотра и телефоны используют основной поток, которому нужно больше трафика. Включите второй поток на камере, если он есть.", "实时画面和手机将使用主码流，需要更多带宽。如果摄像头支持，请开启第二路码流。"]),
    // credentials
    ("cred.title", ["User name and password", "Nome utente e password", "Имя пользователя и пароль", "用户名和密码"]),
    ("cred.text", ["Kept encrypted by the NAS and given only to the Surveillance service; the password is never shown again.", "Custoditi cifrati dal NAS e passati solo al servizio di Videosorveglianza; la password non viene più mostrata.", "Хранятся на NAS в зашифрованном виде и передаются только службе «Видеонаблюдения»; пароль больше не показывается.", "由 NAS 加密保存，只提供给视频监控服务；密码不会再显示。"]),
    ("cred.set", ["Stored for user {user}.", "Memorizzati per l'utente {user}.", "Сохранены для пользователя {user}.", "已为用户 {user} 保存。"]),
    ("cred.not_set", ["Not stored: the NAS cannot sign in to the camera.", "Non memorizzati: il NAS non può accedere alla telecamera.", "Не сохранены: NAS не может войти в камеру.", "未保存：NAS 无法登录摄像头。"]),
    ("cred.save", ["Save credentials", "Salva le credenziali", "Сохранить учётные данные", "保存凭据"]),
    ("cred.saved", ["Credentials saved", "Credenziali salvate", "Учётные данные записаны", "凭据已保存"]),
    ("cred.remove", ["Remove credentials", "Rimuovi le credenziali", "Убрать учётные данные", "移除凭据"]),
    // permissions
    ("perm.title", ["Permissions", "Permessi", "Права", "权限"]),
    ("perm.text", ["Administrators have every right on every camera. Others see only the cameras they have a right on.", "Gli amministratori hanno tutti i permessi su ogni telecamera. Gli altri vedono solo le telecamere su cui hanno un permesso.", "Администраторы имеют все права на все камеры. Остальные видят только камеры, на которые у них есть права.", "管理员拥有所有摄像头的全部权限。其他人只能看到自己有权限的摄像头。"]),
    ("perm.everywhere", ["On every camera:", "Su ogni telecamera:", "На всех камерах:", "适用于所有摄像头："]),
    ("perm.none", ["Nobody but the administrators has rights on this camera.", "Nessuno oltre agli amministratori ha permessi su questa telecamera.", "Кроме администраторов, ни у кого нет прав на эту камеру.", "除管理员外，没有人拥有此摄像头的权限。"]),
    ("perm.live", ["Live view", "Visione dal vivo", "Онлайн-просмотр", "实时查看"]),
    ("perm.playback", ["Playback", "Riproduzione", "Воспроизведение", "回放"]),
    ("perm.export", ["Export", "Esportazione", "Экспорт", "导出"]),
    ("perm.ptz", ["PTZ control", "Controllo PTZ", "Управление PTZ", "云台控制"]),
    ("perm.alerts", ["Alerts", "Avvisi", "Оповещения", "警报"]),
    ("perm.manage", ["Manage", "Gestione", "Настройка", "管理"]),
    ("perm.user", ["User", "Utente", "Пользователь", "用户"]),
    ("perm.group", ["Group", "Gruppo", "Группа", "组"]),
    ("perm.kind", ["User or group", "Utente o gruppo", "Пользователь или группа", "用户或组"]),
    ("perm.name", ["Name", "Nome", "Имя", "名称"]),
    ("perm.add", ["Add", "Aggiungi", "Добавить", "添加"]),
    ("perm.remove", ["Remove {name}", "Rimuovi {name}", "Убрать {name}", "移除 {name}"]),
    // settings
    ("set.lead", ["The defaults of every camera. A camera's own page can set another value for each.", "I valori predefiniti di ogni telecamera. Nella pagina di una telecamera puoi impostare un valore diverso per ciascuno.", "Значения по умолчанию для всех камер. На странице камеры каждое из них можно изменить.", "所有摄像头的默认值。可在各摄像头的页面上为每项设置不同的值。"]),
    ("set.admin_only", ["Only administrators can change these settings.", "Solo gli amministratori possono cambiare queste impostazioni.", "Изменять эти настройки могут только администраторы.", "只有管理员可以更改这些设置。"]),
    ("set.advanced", ["Advanced", "Avanzate", "Дополнительно", "高级"]),
    ("set.default", ["Default ({value})", "Predefinito ({value})", "По умолчанию ({value})", "默认（{value}）"]),
    ("set.use_default", ["Use default", "Usa il predefinito", "Сбросить к умолчанию", "使用默认值"]),
    ("set.err.choice", ["Pick one of the values.", "Scegli uno dei valori.", "Выберите одно из значений.", "请选择一个值。"]),
    ("set.err.number", ["Type a number in the allowed range.", "Scrivi un numero nell'intervallo consentito.", "Введите число в допустимом диапазоне.", "请输入允许范围内的数字。"]),
    ("set.record_mode", ["Recording", "Registrazione", "Запись", "录像"]),
    ("set.record_mode.help", ["On events: only when the camera reports something, so the disks can sleep.", "Sugli eventi: solo quando la telecamera segnala qualcosa, così i dischi possono fermarsi.", "По событиям: только когда камера что-то сообщает, поэтому диски могут засыпать.", "按事件：仅在摄像头报告事件时录像，硬盘可以休眠。"]),
    ("set.mode.events", ["On events", "Sugli eventi", "По событиям", "按事件"]),
    ("set.mode.continuous", ["Continuous", "Continua", "Непрерывно", "连续"]),
    ("set.mode.off", ["Off (live only)", "Disattivata (solo dal vivo)", "Выкл. (только онлайн)", "关闭（仅实时）"]),
    ("set.continuous.warn", ["Continuous recording writes all the time: the disks will not sleep.", "La registrazione continua scrive sempre: i dischi non si fermeranno.", "Непрерывная запись идёт постоянно: диски не будут засыпать.", "连续录像会一直写入：硬盘将无法休眠。"]),
    ("set.record_stream", ["Stream recorded", "Flusso da registrare", "Поток для записи", "录制哪路码流"]),
    ("set.pre_s", ["Pre-roll", "Pre-evento", "Предзапись", "预录"]),
    ("set.pre_s.help", ["Seconds kept in memory and saved before each event (at most 30).", "Secondi tenuti in memoria e salvati prima di ogni evento (al massimo 30).", "Секунды, которые хранятся в памяти и сохраняются перед каждым событием (не более 30).", "在内存中保留并于每个事件前保存的秒数（最多 30）。"]),
    ("set.post_s", ["Post-roll", "Post-evento", "Послезапись", "延录"]),
    ("set.post_s.help", ["Seconds recorded after the event ends; a new event extends it.", "Secondi registrati dopo la fine dell'evento; un nuovo evento li prolunga.", "Секунды записи после окончания события; новое событие продлевает её.", "事件结束后继续录制的秒数；新事件会延长录制。"]),
    ("set.keep_days", ["Keep recordings for", "Conserva le registrazioni per", "Хранить записи", "录像保留时间"]),
    ("set.keep_days.help", ["0: no age limit. Offices in Italy and the EU are usually expected to keep footage only from 24 hours to about a week.", "0: nessun limite di età. In Italia e nell'UE agli uffici di solito si chiede di conservare le riprese da 24 ore a circa una settimana.", "0 — без ограничения по сроку. В Италии и ЕС офисам обычно предписывается хранить записи от 24 часов до примерно недели.", "0：不限时间。在意大利和欧盟，办公场所通常只应保留录像 24 小时至约一周。"]),
    ("set.no_limit", ["No limit", "Nessun limite", "Без ограничений", "不限"]),
    ("set.quota", ["Space per camera", "Spazio per telecamera", "Место на камеру", "每个摄像头的空间"]),
    ("set.quota.help", ["In GB; 0: no quota (the oldest recordings go when the volume is nearly full anyway).", "In GB; 0: nessuna quota (le registrazioni più vecchie vengono comunque eliminate quando il volume è quasi pieno).", "В ГБ; 0 — без квоты (самые старые записи всё равно удаляются, когда том почти заполнен).", "单位 GB；0：不设配额（卷快满时仍会删除最旧的录像）。"]),
    ("set.no_quota", ["No quota", "Nessuna quota", "Без квоты", "无配额"]),
    ("set.audio", ["Record audio", "Registra l'audio", "Записывать звук", "录制音频"]),
    ("set.audio.help", ["Off by default: recording sound is more sensitive under privacy law.", "Disattivato di norma: registrare il suono è più delicato per le leggi sulla privacy.", "По умолчанию выключено: запись звука строже регулируется законами о конфиденциальности.", "默认关闭：录制声音在隐私法规上更为敏感。"]),
    ("set.event_source", ["Event source", "Origine degli eventi", "Источник событий", "事件来源"]),
    ("set.event_source.help", ["Automatic takes the best the camera offers: its own event stream, then an ONVIF subscription, then polling.", "Automatica sceglie la migliore offerta dalla telecamera: il suo flusso di eventi, poi la sottoscrizione ONVIF, poi l'interrogazione periodica.", "«Автоматически» выбирает лучшее, что предлагает камера: её поток событий, затем подписку ONVIF, затем опрос.", "“自动”会选择摄像头提供的最佳方式：其事件流，其次是 ONVIF 订阅，最后是轮询。"]),
    ("set.quiet_warn_h", ["Warn after no events for", "Avvisa dopo nessun evento per", "Предупреждать, если нет событий", "无事件多久后警告"]),
    ("set.quiet_warn_h.help", ["0: learned from the camera's own pattern.", "0: appreso dall'andamento della telecamera.", "0 — определяется по обычной активности камеры.", "0：根据摄像头自身的规律学习。"]),
    ("set.learned", ["Learned", "Appreso", "Обучаемое", "自动学习"]),
    ("set.quiet_timeout_s", ["End an event after", "Termina un evento dopo", "Завершать событие через", "事件结束等待"]),
    ("set.quiet_timeout_s.help", ["For cameras that send pulses without an end: seconds without a new pulse.", "Per le telecamere che inviano impulsi senza fine: secondi senza un nuovo impulso.", "Для камер, которые шлют импульсы без окончания: секунды без нового импульса.", "适用于只发送脉冲而不发送结束的摄像头：无新脉冲的秒数。"]),
    ("set.merge_gap_s", ["Merge events closer than", "Unisci eventi più vicini di", "Объединять события ближе чем", "合并间隔小于"]),
    ("set.merge_gap_s.help", ["Two recordings this close become one.", "Due registrazioni così vicine diventano una sola.", "Две записи с таким промежутком объединяются в одну.", "间隔这么近的两段录像会合并为一段。"]),
    ("set.max_clip_s", ["Longest recording", "Registrazione più lunga", "Максимальная длина записи", "单段录像最长"]),
    ("set.max_clip_s.help", ["A longer event goes on in a new recording.", "Un evento più lungo continua in una nuova registrazione.", "Более длинное событие продолжается в новой записи.", "更长的事件会在新录像中继续。"]),
    // --- V2: recordings (work package U) ---
    ("kind.manual", ["Manual recording", "Registrazione manuale", "Ручная запись", "手动录像"]),
    ("camerr.no_storage", ["No location for recordings is chosen yet, or it cannot be written.", "Non è ancora stata scelta una posizione per le registrazioni, oppure non è scrivibile.", "Место для записей ещё не выбрано, или в него нельзя записывать.", "尚未选择录像存放位置，或该位置无法写入。"]),
    ("camerr.stream_failed", ["The camera's video stream cannot be read.", "Non si riesce a leggere il flusso video della telecamera.", "Не удаётся прочитать видеопоток камеры.", "无法读取摄像头的视频流。"]),
    ("camerr.disk_full", ["The recordings volume is full: the oldest recordings are deleted to make room.", "Il volume delle registrazioni è pieno: le registrazioni più vecchie vengono eliminate per fare spazio.", "Том с записями заполнен: самые старые записи удаляются, чтобы освободить место.", "录像所在的卷已满：正在删除最旧的录像以腾出空间。"]),
    ("rec.title", ["Recording", "Registrazione", "Запись", "录像"]),
    ("rec.badge", ["Recording", "In registrazione", "Идёт запись", "正在录像"]),
    ("rec.badge.manual", ["Recording (manual)", "In registrazione (manuale)", "Идёт запись (вручную)", "正在录像（手动）"]),
    ("rec.record", ["Record", "Registra", "Записать", "录像"]),
    ("rec.for_how_long", ["For how long?", "Per quanto tempo?", "Как долго?", "录多久？"]),
    ("rec.until_stop", ["Until I stop", "Finché non la fermo", "Пока не остановлю", "直到我停止"]),
    ("rec.manual_running", ["Manual recording by {user}", "Registrazione manuale di {user}", "Ручная запись ({user})", "{user} 的手动录像"]),
    ("rec.left", ["{time} left", "ancora {time}", "осталось {time}", "剩余 {time}"]),
    ("rec.until_stopped", ["until stopped", "finché non viene fermata", "до остановки", "直到停止"]),
    ("rec.extend", ["Extend +30 min", "Prolunga di 30 min", "Продлить на 30 мин", "延长 30 分钟"]),
    ("rec.stop", ["Stop", "Ferma", "Остановить", "停止"]),
    ("rec.err.cannot", ["This camera cannot record now: check that it is enabled and that a location for recordings is chosen.", "Questa telecamera ora non può registrare: controlla che sia attiva e che sia stata scelta una posizione per le registrazioni.", "Эта камера сейчас не может записывать: проверьте, что она включена и что выбрано место для записей.", "此摄像头当前无法录像：请检查它已启用，并且已选择录像存放位置。"]),
    ("rec.sum.events", ["Recording: on events, {pre} before, {post} after, {keep}", "Registrazione: sugli eventi, {pre} prima, {post} dopo, {keep}", "Запись: по событиям, {pre} до, {post} после, {keep}", "录像：按事件，事件前 {pre}，事件后 {post}，{keep}"]),
    ("rec.sum.continuous", ["Recording: continuous, {keep}", "Registrazione: continua, {keep}", "Запись: непрерывная, {keep}", "录像：连续，{keep}"]),
    ("rec.sum.off", ["Recording: off (live view only)", "Registrazione: disattivata (solo visione dal vivo)", "Запись: выключена (только просмотр)", "录像：关闭（仅实时查看）"]),
    ("rec.keep.days", ["kept {days}", "conservate {days}", "хранятся {days}", "保留 {days}"]),
    ("rec.keep.none", ["kept with no age limit", "conservate senza limite di tempo", "хранятся без ограничения срока", "保留时间不限"]),
    ("rec.now.since", ["Recording since {time}", "In registrazione dalle {time}", "Запись идёт с {time}", "自 {time} 起正在录像"]),
    ("rec.now.post", ["Finishing the recording (after the event)", "Chiusura della registrazione (dopo l'evento)", "Завершение записи (после события)", "正在完成录像（事件后）"]),
    ("rec.now.idle", ["Not recording now", "Ora non sta registrando", "Сейчас запись не идёт", "当前未在录像"]),
    ("rec.now.last", ["Not recording now · the last recording ended {time}", "Ora non sta registrando · l'ultima registrazione è terminata {time}", "Сейчас запись не идёт · последняя запись завершилась {time}", "当前未在录像 · 上次录像结束：{time}"]),
    ("rec.see_events", ["Recordings of this camera", "Registrazioni di questa telecamera", "Записи этой камеры", "此摄像头的录像"]),
    ("ev.lead", ["Recordings, newest first.", "Registrazioni, dalla più recente.", "Записи, сначала новые.", "录像，最新的在前。"]),
    ("ev.filter", ["Camera", "Telecamera", "Камера", "摄像头"]),
    ("ev.all", ["All cameras", "Tutte le telecamere", "Все камеры", "所有摄像头"]),
    ("ev.manual_by", ["Manual, by {user}", "Manuale, di {user}", "Вручную ({user})", "手动（{user}）"]),
    ("ev.continuous", ["Continuous", "Continua", "Непрерывная", "连续录像"]),
    ("ev.unknown", ["Recovered (cause unknown)", "Recuperata (causa sconosciuta)", "Восстановлена (причина неизвестна)", "已恢复（原因未知）"]),
    ("ev.events", ["Events: {n}", "Eventi: {n}", "Событий: {n}", "事件：{n}"]),
    ("ev.trigger", ["Started by an event at {time}", "Avviata da un evento alle {time}", "Начата событием в {time}", "由 {time} 的事件触发"]),
    ("ev.open", ["Recording…", "In registrazione…", "Идёт запись…", "正在录像…"]),
    ("ev.download", ["Download", "Scarica", "Скачать", "下载"]),
    ("ev.more", ["Load more", "Carica altre", "Загрузить ещё", "加载更多"]),
    ("ev.empty.title", ["No recordings yet", "Ancora nessuna registrazione", "Записей пока нет", "暂无录像"]),
    ("ev.empty.text", ["Recordings appear here when a camera sees an event or someone starts a recording.", "Le registrazioni compaiono qui quando una telecamera rileva un evento o qualcuno avvia una registrazione.", "Записи появляются здесь, когда камера фиксирует событие или кто-то запускает запись.", "当摄像头检测到事件或有人开始录像时，录像会显示在这里。"]),
    ("ev.nostore.title", ["Recordings have no location yet", "Le registrazioni non hanno ancora una posizione", "Для записей ещё не выбрано место", "尚未设置录像存放位置"]),
    ("ev.nostore.admin", ["Choose the volume recordings go to; nothing is recorded until then.", "Scegli il volume in cui salvare le registrazioni; fino ad allora non viene registrato nulla.", "Выберите том для записей; до этого ничего не записывается.", "请选择存放录像的卷；在此之前不会录像。"]),
    ("ev.nostore.user", ["An administrator has to choose where recordings are kept; nothing is recorded until then.", "Un amministratore deve scegliere dove conservare le registrazioni; fino ad allora non viene registrato nulla.", "Администратор должен выбрать место для записей; до этого ничего не записывается.", "需要管理员选择录像存放位置；在此之前不会录像。"]),
    ("ev.nostore.warn", ["Nothing can be recorded right now: the recordings location is not ready.", "Ora non si può registrare nulla: la posizione delle registrazioni non è pronta.", "Сейчас ничего не записывается: место для записей не готово.", "当前无法录像：录像存放位置尚未就绪。"]),
    ("store.title", ["Recordings location", "Posizione delle registrazioni", "Место для записей", "录像存放位置"]),
    ("store.lead", ["The volume recordings are kept on, in a folder of their own.", "Il volume in cui vengono conservate le registrazioni, in una cartella dedicata.", "Том, на котором хранятся записи, в отдельной папке.", "存放录像的卷，录像保存在其专用文件夹中。"]),
    ("store.volume", ["Volume", "Volume", "Том", "卷"]),
    ("store.folder", ["Folder", "Cartella", "Папка", "文件夹"]),
    ("store.space", ["Free space", "Spazio libero", "Свободно", "可用空间"]),
    ("store.space.v", ["{free} free of {total}", "{free} liberi su {total}", "{free} свободно из {total}", "{total} 中可用 {free}"]),
    ("store.recorded", ["Recordings", "Registrazioni", "Записи", "录像"]),
    ("store.guard", ["Space ran low: the oldest recordings were deleted before their time (since {time}).", "Lo spazio è finito: le registrazioni più vecchie sono state eliminate prima del tempo (da {time}).", "Место заканчивалось: самые старые записи удалены раньше срока (с {time}).", "空间不足：最旧的录像已被提前删除（自 {time} 起）。"]),
    ("store.not_set", ["No location is chosen yet: nothing is recorded until one is.", "Non è ancora stata scelta una posizione: finché non la scegli non viene registrato nulla.", "Место ещё не выбрано: пока его нет, ничего не записывается.", "尚未选择位置：选择之前不会录像。"]),
    ("store.not_ready", ["The recordings folder cannot be used right now.", "Ora la cartella delle registrazioni non è utilizzabile.", "Папку для записей сейчас нельзя использовать.", "录像文件夹当前无法使用。"]),
    ("store.pick", ["Volume for recordings", "Volume per le registrazioni", "Том для записей", "用于录像的卷"]),
    ("store.suggested", ["Suggested", "Consigliato", "Рекомендуется", "推荐"]),
    ("store.no_volumes", ["No data volume is available. Create a data volume first: the system volume is never used for recordings.", "Nessun volume dati disponibile. Crea prima un volume dati: il volume di sistema non viene mai usato per le registrazioni.", "Нет доступного тома данных. Сначала создайте том данных: системный том для записей не используется.", "没有可用的数据卷。请先创建数据卷：系统卷不会用于录像。"]),
    ("store.locked", ["This location holds recordings, so another volume cannot be chosen for now.", "Questa posizione contiene registrazioni, quindi per ora non si può scegliere un altro volume.", "Здесь уже есть записи, поэтому другой том пока выбрать нельзя.", "此位置已有录像，因此暂时无法选择其他卷。"]),
    ("store.use", ["Use this volume", "Usa questo volume", "Использовать этот том", "使用此卷"]),
    ("store.choose", ["Choose a location", "Scegli una posizione", "Выбрать место", "选择位置"]),
    ("store.notice.title", ["Choose where recordings are kept", "Scegli dove conservare le registrazioni", "Выберите место для записей", "选择录像存放位置"]),
    ("store.notice.text", ["Cameras record only once a location for recordings is chosen. The largest data volume is suggested.", "Le telecamere registrano solo dopo che è stata scelta una posizione per le registrazioni. Viene proposto il volume dati più grande.", "Камеры начнут записывать только после выбора места для записей. Предлагается самый большой том данных.", "选择录像存放位置后，摄像头才会录像。系统会推荐最大的数据卷。"]),
    ("store.later", ["Not now", "Non ora", "Не сейчас", "以后再说"]),
    // V3: live video and the smart Record list (work package U)
    ("live.connecting", ["Connecting…", "Connessione…", "Подключение…", "正在连接…"]),
    ("live.reconnecting", ["Reconnecting…", "Riconnessione…", "Переподключение…", "正在重新连接…"]),
    ("live.err.unavailable", ["The camera's video is not available right now.", "Il video della telecamera ora non è disponibile.", "Видео с камеры сейчас недоступно.", "摄像头视频当前不可用。"]),
    ("live.err.retrying", ["Trying again…", "Nuovo tentativo…", "Повторная попытка…", "正在重试…"]),
    ("live.err.unsupported_codec", ["This browser cannot play this camera's video.", "Questo browser non può riprodurre il video di questa telecamera.", "Этот браузер не может воспроизвести видео этой камеры.", "此浏览器无法播放该摄像头的视频。"]),
    ("live.err.disabled", ["This camera is disabled.", "Questa telecamera è disattivata.", "Эта камера отключена.", "此摄像头已停用。"]),
    ("live.err.forbidden", ["You can no longer watch this camera.", "Non puoi più guardare questa telecamera.", "Вы больше не можете смотреть эту камеру.", "您已无权查看此摄像头。"]),
    ("live.err.no_mse", ["This browser cannot play live video.", "Questo browser non può riprodurre video dal vivo.", "Этот браузер не может воспроизводить видео в реальном времени.", "此浏览器无法播放实时视频。"]),
    ("live.fallback.codec", ["Shown in lower quality: this browser cannot play the camera's main stream (H.265)", "Mostrato in qualità inferiore: questo browser non può riprodurre il flusso principale della telecamera (H.265)", "Показано в более низком качестве: этот браузер не может воспроизвести основной поток камеры (H.265)", "以较低画质显示：此浏览器无法播放摄像头的主码流 (H.265)"]),
    ("live.fallback.missing", ["Shown in lower quality: this camera has no main stream", "Mostrato in qualità inferiore: questa telecamera non ha un flusso principale", "Показано в более низком качестве: у этой камеры нет основного потока", "以较低画质显示：此摄像头没有主码流"]),
    ("live.video", ["Live video of {name}", "Video dal vivo di {name}", "Видео с камеры {name} в реальном времени", "{name} 的实时视频"]),
    ("live.enlarge", ["Enlarge", "Ingrandisci", "Увеличить", "放大"]),
    ("live.back", ["All cameras", "Tutte le telecamere", "Все камеры", "所有摄像头"]),
    ("live.settings", ["Camera settings", "Impostazioni telecamera", "Настройки камеры", "摄像头设置"]),
    ("live.viewers", ["{n} people watching", "{n} persone stanno guardando", "Смотрят: {n}", "{n} 人正在观看"]),
    ("live.size", ["Picture: {w} × {h}", "Immagine: {w} × {h}", "Изображение: {w} × {h}", "画面：{w} × {h}"]),
    ("live.not_found", ["This camera does not exist or you cannot watch it.", "Questa telecamera non esiste o non puoi guardarla.", "Эта камера не существует или вам нельзя её смотреть.", "此摄像头不存在，或您无权查看。"]),
    ("live.disabled", ["Camera disabled", "Telecamera disattivata", "Камера отключена", "摄像头已停用"]),
    ("live.empty.admin.video", ["Add a camera to watch it live here.", "Aggiungi una telecamera per guardarla qui dal vivo.", "Добавьте камеру, чтобы смотреть её здесь в реальном времени.", "添加摄像头后，即可在这里观看实时画面。"]),
    ("cam.watch_live", ["Watch live", "Guarda dal vivo", "Смотреть онлайн", "观看实时画面"]),
    ("rec.until_pick", ["Until…", "Fino alle…", "До…", "直到…"]),
    ("rec.custom", ["Custom…", "Personalizzata…", "Другое…", "自定义…"]),
    ("rec.until_at", ["Until {time}", "Fino alle {time}", "До {time}", "直到 {time}"]),
    ("rec.until_tomorrow", ["Until {time} tomorrow", "Fino alle {time} di domani", "До {time} завтра", "直到明天 {time}"]),
    ("rec.time", ["Time", "Ora", "Время", "时间"]),
    ("rec.amount", ["Length", "Durata", "Длительность", "时长"]),
    ("rec.unit", ["Unit", "Unità", "Единица", "单位"]),
    ("rec.minutes", ["minutes", "minuti", "минут", "分钟"]),
    ("rec.hours", ["hours", "ore", "часов", "小时"]),
    ("rec.go", ["Start", "Avvia", "Начать", "开始"]),
    ("rec.apply", ["Apply", "Applica", "Применить", "应用"]),
    ("rec.change_end", ["Change end…", "Cambia fine…", "Изменить окончание…", "更改结束时间…"]),
    ("rec.new_end", ["Record until when?", "Registrare fino a quando?", "До какого времени записывать?", "录到什么时候？"]),
    ("rec.err.time", ["Enter a time.", "Inserisci un orario.", "Введите время.", "请输入时间。"]),
    ("rec.err.number", ["Enter a length of at least 1 minute.", "Inserisci una durata di almeno 1 minuto.", "Введите длительность не меньше 1 минуты.", "请输入至少 1 分钟的时长。"]),
    ("rec.err.too_long", ["A manual recording lasts at most 7 days.", "Una registrazione manuale dura al massimo 7 giorni.", "Ручная запись длится не более 7 дней.", "手动录像最长 7 天。"]),
];

/// The texts of V4 (the Timeline screen: player, lanes, event list, calendar, export, locks,
/// shortcuts): key → [en, it, ru, zh-CN], looked up after [`V1`].
pub const V4: &[(&str, [&str; 4])] = &[
    ("tl.last24", ["Last 24 hours", "Ultime 24 ore", "Последние 24 часа", "最近 24 小时"]),
    ("tl.today", ["Today", "Oggi", "Сегодня", "今天"]),
    ("tl.yesterday", ["Yesterday", "Ieri", "Вчера", "昨天"]),
    ("tl.day.prev", ["Previous day", "Giorno precedente", "Предыдущий день", "前一天"]),
    ("tl.day.next", ["Next day", "Giorno successivo", "Следующий день", "后一天"]),
    ("tl.range.open", ["{range}: choose a day", "{range}: scegli un giorno", "{range}: выбрать день", "{range}：选择日期"]),
    ("tl.range", ["Range", "Intervallo", "Интервал", "时间段"]),
    ("tl.f.cameras", ["Cameras", "Telecamere", "Камеры", "摄像头"]),
    ("tl.f.cams_n", ["Cameras: {n}", "Telecamere: {n}", "Камер: {n}", "摄像头：{n}"]),
    ("tl.f.kinds", ["Event types", "Tipi di evento", "Типы событий", "事件类型"]),
    ("tl.f.all_kinds", ["All types", "Tutti i tipi", "Все типы", "所有类型"]),
    ("tl.f.kinds_n", ["Types: {n}", "Tipi: {n}", "Типов: {n}", "类型：{n}"]),
    ("tl.f.unreviewed", ["Unreviewed", "Da rivedere", "Непросмотренные", "未查看"]),
    ("tl.f.locked", ["Locked", "Protetti", "Защищённые", "已锁定"]),
    ("tl.f.clear", ["Clear filters", "Azzera filtri", "Сбросить фильтры", "清除筛选"]),
    ("tl.k.line", ["Line crossing / intrusion", "Attraversamento linea / intrusione", "Пересечение линии / вторжение", "越线 / 区域入侵"]),
    ("tl.empty.cams", ["No camera to play back", "Nessuna telecamera da riprodurre", "Нет камер для просмотра записей", "没有可回放的摄像头"]),
    ("tl.empty.cams.text", ["Recordings appear here for the cameras you may play back.", "Qui compaiono le registrazioni delle telecamere che puoi riprodurre.", "Здесь появляются записи камер, которые вам разрешено просматривать.", "这里显示您有权回放的摄像头的录像。"]),
    ("tl.empty.range", ["No recordings in this range.", "Nessuna registrazione in questo intervallo.", "В этом интервале нет записей.", "此时间段内没有录像。"]),
    ("tl.end", ["No more footage", "Non ci sono altre registrazioni", "Записей дальше нет", "没有更多录像"]),
    ("tl.err.no_footage", ["No footage at this time.", "Nessuna registrazione in questo momento.", "В это время записей нет.", "此时间没有录像。"]),
    ("tl.err.unavailable", ["The recordings cannot be read right now.", "Ora le registrazioni non si possono leggere.", "Записи сейчас недоступны для чтения.", "录像当前无法读取。"]),
    ("tl.fast", ["Fast", "Veloce", "Быстро", "快速"]),
    ("tl.video", ["Recording of {name}", "Registrazione di {name}", "Запись камеры {name}", "{name} 的录像"]),
    ("tl.controls", ["Playback", "Riproduzione", "Воспроизведение", "回放"]),
    ("tl.play", ["Play", "Riproduci", "Воспроизвести", "播放"]),
    ("tl.pause", ["Pause", "Pausa", "Пауза", "暂停"]),
    ("tl.prev_event", ["Previous event", "Evento precedente", "Предыдущее событие", "上一个事件"]),
    ("tl.next_event", ["Next event", "Evento successivo", "Следующее событие", "下一个事件"]),
    ("tl.back10", ["Back 10 seconds", "Indietro di 10 secondi", "Назад на 10 секунд", "后退 10 秒"]),
    ("tl.fwd10", ["Forward 10 seconds", "Avanti di 10 secondi", "Вперёд на 10 секунд", "前进 10 秒"]),
    ("tl.speed", ["Speed", "Velocità", "Скорость", "速度"]),
    ("tl.smart", ["Smart speed", "Velocità intelligente", "Умная скорость", "智能速度"]),
    ("tl.smart.help", ["Plays at 8× where nothing happened, at the chosen speed during events", "Riproduce a 8× dove non succede nulla e alla velocità scelta durante gli eventi", "Воспроизводит в 8× там, где ничего не происходит, и с выбранной скоростью во время событий", "无事件时以 8× 播放，事件期间以所选速度播放"]),
    ("tl.export", ["Export", "Esporta", "Экспорт", "导出"]),
    ("tl.lock", ["Lock", "Proteggi", "Защитить", "锁定"]),
    ("tl.locked", ["Locked", "Protetto", "Защищено", "已锁定"]),
    ("tl.copy_link", ["Copy link at this time", "Copia link a quest'ora", "Скопировать ссылку на это время", "复制此时刻的链接"]),
    ("tl.link_copied", ["Link copied", "Link copiato", "Ссылка скопирована", "链接已复制"]),
    ("tl.grid", ["2×2", "2×2", "2×2", "2×2"]),
    ("tl.fullscreen", ["Full screen", "Schermo intero", "Во весь экран", "全屏"]),
    ("tl.no_audio", ["These recordings have no sound", "Queste registrazioni non hanno audio", "В этих записях нет звука", "这些录像没有声音"]),
    ("tl.lanes", ["Timeline: click to play from a time, drag to scrub", "Cronologia: clic per riprodurre da un'ora, trascina per scorrere", "Хронология: щелчок — воспроизвести с этого времени, перетаскивание — перемотка", "时间线：点击从该时间播放，拖动以快速浏览"]),
    ("tl.lane.main", ["Show {name} in the player", "Mostra {name} nel lettore", "Показать {name} в плеере", "在播放器中显示 {name}"]),
    ("tl.quiet", ["Quiet {time}", "Nessuna attività per {time}", "Тишина {time}", "无活动 {time}"]),
    ("tl.zoom", ["Zoom", "Zoom", "Масштаб", "缩放"]),
    ("tl.zoom.in", ["Zoom in", "Ingrandisci", "Увеличить", "放大"]),
    ("tl.zoom.out", ["Zoom out", "Riduci", "Уменьшить", "缩小"]),
    ("tl.zoom.fit", ["Whole range", "Intervallo intero", "Весь интервал", "整个时间段"]),
    ("tl.real_time", ["Real time", "Tempo reale", "Реальное время", "真实时间"]),
    ("tl.sel.in", ["Start here", "Inizio qui", "Начало здесь", "从此处开始"]),
    ("tl.sel.out", ["End here", "Fine qui", "Конец здесь", "到此处结束"]),
    ("tl.sel.clear", ["Clear range", "Annulla intervallo", "Сбросить интервал", "清除时间段"]),
    ("tl.events_new", ["Events ({n} new)", "Eventi ({n} nuovi)", "События (новых: {n})", "事件（{n} 个新）"]),
    ("tl.tab.events_new", ["Events ({n} new)", "Eventi ({n} nuovi)", "События (новых: {n})", "事件（{n} 个新）"]),
    ("tl.review_all", ["Mark all reviewed", "Segna tutti come visti", "Отметить все просмотренными", "全部标记为已查看"]),
    ("tl.reviewed", ["Reviewed", "Visto", "Просмотрено", "已查看"]),
    ("tl.reviewed_n", ["Marked reviewed: {n}", "Segnati come visti: {n}", "Отмечено просмотренными: {n}", "已标记为已查看：{n}"]),
    ("tl.mark_one", ["Mark reviewed: {time}, {camera}", "Segna come visto: {time}, {camera}", "Отметить просмотренным: {time}, {camera}", "标记为已查看：{time}，{camera}"]),
    ("tl.card", ["{time}, {what}, {camera}, {length}: play", "{time}, {what}, {camera}, {length}: riproduci", "{time}, {what}, {camera}, {length}: воспроизвести", "{time}，{what}，{camera}，{length}：播放"]),
    ("tl.list.empty", ["No events in this range with these filters.", "Nessun evento in questo intervallo con questi filtri.", "В этом интервале нет событий с такими фильтрами.", "此时间段内没有符合筛选条件的事件。"]),
    ("tl.no_more_events", ["No more events", "Non ci sono altri eventi", "Других событий нет", "没有更多事件"]),
    ("tl.close", ["Close", "Chiudi", "Закрыть", "关闭"]),
    ("tl.note", ["Note", "Nota", "Заметка", "备注"]),
    ("tl.cal.title", ["Choose a day", "Scegli un giorno", "Выберите день", "选择日期"]),
    ("tl.cal.prev", ["Previous month", "Mese precedente", "Предыдущий месяц", "上个月"]),
    ("tl.cal.next", ["Next month", "Mese successivo", "Следующий месяц", "下个月"]),
    ("tl.cal.day", ["{date}: {n} events, {new} new", "{date}: {n} eventi, {new} nuovi", "{date}: событий {n}, новых {new}", "{date}：{n} 个事件，{new} 个新"]),
    ("tl.cal.day_future", ["{date}: not yet", "{date}: non ancora", "{date}: ещё не наступил", "{date}：尚未到来"]),
    ("tl.cal.day_gone", ["{date}: deleted by retention", "{date}: eliminato dalla conservazione", "{date}: удалено по сроку хранения", "{date}：已按保留期限删除"]),
    ("tl.export.title", ["Export a clip", "Esporta una clip", "Экспорт фрагмента", "导出片段"]),
    ("tl.export.no_range", ["Select a range with Start here and End here, or play a clip.", "Seleziona un intervallo con Inizio qui e Fine qui, oppure riproduci una clip.", "Выберите интервал кнопками «Начало здесь» и «Конец здесь» или воспроизведите фрагмент.", "请用“从此处开始”和“到此处结束”选择时间段，或播放一个片段。"]),
    ("tl.export.merge", ["Merge into one zip", "Unisci in un unico zip", "Объединить в один zip", "合并为一个 zip"]),
    ("tl.export.go", ["Export", "Esporta", "Экспортировать", "导出"]),
    ("tl.export.ready", ["The export is ready to download.", "L'esportazione è pronta da scaricare.", "Экспорт готов к загрузке.", "导出已可下载。"]),
    ("tl.export.zip", ["Download zip", "Scarica zip", "Скачать zip", "下载 zip"]),
    ("tl.export.file_empty", ["{name}: no footage in this range", "{name}: nessuna registrazione in questo intervallo", "{name}: в этом интервале нет записей", "{name}：此时间段内没有录像"]),
    ("tl.lock.title", ["Lock a range", "Proteggi un intervallo", "Защитить интервал", "锁定时间段"]),
    ("tl.lock.lead", ["Locked footage is never deleted by retention or when space runs low.", "Le registrazioni protette non vengono mai eliminate dalla conservazione né quando lo spazio finisce.", "Защищённые записи не удаляются ни по сроку хранения, ни при нехватке места.", "锁定的录像不会因保留期限或空间不足而被删除。"]),
    ("tl.lock.expiry", ["Keep locked", "Mantieni protetto", "Держать защиту", "锁定期限"]),
    ("tl.lock.never", ["Until unlocked", "Finché non viene sbloccato", "Пока не снята", "直到解除锁定"]),
    ("tl.lock.days", ["{n} days", "{n} giorni", "{n} дн.", "{n} 天"]),
    ("tl.lock.go", ["Lock", "Proteggi", "Защитить", "锁定"]),
    ("tl.lock.done", ["Range locked", "Intervallo protetto", "Интервал защищён", "时间段已锁定"]),
    ("tl.lock.existing", ["Locks over this range", "Protezioni su questo intervallo", "Защиты в этом интервале", "此时间段内的锁定"]),
    ("tl.unlock", ["Unlock", "Sblocca", "Снять защиту", "解除锁定"]),
    ("tl.unlock.done", ["Lock removed", "Protezione rimossa", "Защита снята", "已解除锁定"]),
    ("tl.keys.title", ["Keyboard shortcuts", "Scorciatoie da tastiera", "Сочетания клавиш", "键盘快捷键"]),
    ("tl.keys.lead", ["They work when the cursor is not in a text field.", "Funzionano quando il cursore non è in un campo di testo.", "Работают, когда курсор не в текстовом поле.", "光标不在文本框中时可用。"]),
    ("tl.keys.play", ["Play / pause", "Riproduci / pausa", "Воспроизведение / пауза", "播放 / 暂停"]),
    ("tl.keys.speed", ["Slower / faster", "Più lento / più veloce", "Медленнее / быстрее", "减速 / 加速"]),
    ("tl.keys.skip10", ["Back / forward 10 seconds", "Indietro / avanti di 10 secondi", "Назад / вперёд на 10 секунд", "后退 / 前进 10 秒"]),
    ("tl.keys.skip60", ["Back / forward 1 minute", "Indietro / avanti di 1 minuto", "Назад / вперёд на 1 минуту", "后退 / 前进 1 分钟"]),
    ("tl.keys.frame", ["One frame back / forward (paused)", "Un fotogramma indietro / avanti (in pausa)", "Кадр назад / вперёд (на паузе)", "后退 / 前进一帧（暂停时）"]),
    ("tl.keys.event", ["Next / previous event", "Evento successivo / precedente", "Следующее / предыдущее событие", "下一个 / 上一个事件"]),
    ("tl.keys.unreviewed", ["Next / previous unreviewed event", "Evento da rivedere successivo / precedente", "Следующее / предыдущее непросмотренное событие", "下一个 / 上一个未查看事件"]),
    ("tl.keys.day", ["Previous / next day", "Giorno precedente / successivo", "Предыдущий / следующий день", "前一天 / 后一天"]),
    ("tl.keys.ends", ["First / latest footage", "Prima / ultima registrazione", "Первая / последняя запись", "最早 / 最新录像"]),
    ("tl.keys.zoom", ["Zoom in / out, whole range", "Ingrandisci / riduci, intervallo intero", "Увеличить / уменьшить, весь интервал", "放大 / 缩小，整个时间段"]),
    ("tl.keys.lane", ["Camera n in the player", "Telecamera n nel lettore", "Камера n в плеере", "在播放器中显示第 n 个摄像头"]),
    ("tl.keys.grid", ["2×2 grid / one camera", "Griglia 2×2 / una telecamera", "Сетка 2×2 / одна камера", "2×2 网格 / 单个摄像头"]),
    ("tl.keys.range", ["Range start / end, export it", "Inizio / fine intervallo, esportalo", "Начало / конец интервала, экспорт", "时间段开始 / 结束，导出"]),
    ("tl.keys.review", ["Mark reviewed (Shift: all shown)", "Segna come visto (Maiusc: tutti quelli mostrati)", "Отметить просмотренным (Shift: все показанные)", "标记为已查看（Shift：全部显示的）"]),
    ("tl.keys.mute", ["Sound (none in these recordings)", "Audio (assente in queste registrazioni)", "Звук (в этих записях нет)", "声音（这些录像没有）"]),
    ("tl.keys.full", ["Full screen", "Schermo intero", "Во весь экран", "全屏"]),
    ("tl.keys.live", ["Back to live", "Torna alla visione dal vivo", "Вернуться к онлайн-просмотру", "返回实时画面"]),
    ("tl.keys.esc", ["Clear the selection, close dialogs", "Annulla la selezione, chiudi le finestre", "Сбросить выделение, закрыть окна", "清除选择，关闭对话框"]),
    ("tl.keys.sheet", ["This list", "Questo elenco", "Этот список", "此列表"]),
    ("tl.open_here", ["Timeline", "Cronologia", "Хронология", "时间线"]),
];

/// The texts of V5 (alerts, snoozes, rules, counts, MQTT / Home Assistant, webhooks): key →
/// [en, it, ru, zh-CN], looked up after [`V4`].
pub const V5: &[(&str, [&str; 4])] = &[
    // snooze
    ("snz.snooze", ["Snooze alerts…", "Silenzia avvisi…", "Отключить оповещения…", "暂停警报…"]),
    ("snz.snooze_all", ["Snooze all cameras…", "Silenzia tutte le telecamere…", "Отключить для всех камер…", "暂停所有摄像头…"]),
    ("snz.change", ["Change…", "Cambia…", "Изменить…", "更改…"]),
    ("snz.cancel", ["Cancel snooze", "Annulla silenzio", "Возобновить оповещения", "取消暂停"]),
    ("snz.cancel_for", ["Cancel snooze: {camera}", "Annulla silenzio: {camera}", "Возобновить оповещения: {camera}", "取消暂停：{camera}"]),
    ("snz.for_how_long", ["No alerts for:", "Nessun avviso per:", "Без оповещений:", "暂停时长："]),
    ("snz.m20", ["20 minutes", "20 minuti", "20 минут", "20 分钟"]),
    ("snz.h1", ["1 hour", "1 ora", "1 час", "1 小时"]),
    ("snz.h2", ["2 hours", "2 ore", "2 часа", "2 小时"]),
    ("snz.h4", ["4 hours", "4 ore", "4 часа", "4 小时"]),
    ("snz.h8", ["8 hours", "8 ore", "8 часов", "8 小时"]),
    ("snz.rest", ["Rest of the day", "Resto della giornata", "До конца дня", "今天剩余时间"]),
    ("snz.everyone", ["For everyone", "Per tutti", "Для всех", "对所有人"]),
    ("snz.until", ["Snoozed until {time}", "Silenziata fino alle {time}", "Оповещения отключены до {time}", "已暂停至 {time}"]),
    ("snz.everyone_until", ["Snoozed for everyone until {time}", "Silenziata per tutti fino alle {time}", "Оповещения отключены для всех до {time}", "已对所有人暂停至 {time}"]),
    ("snz.all_until", ["All cameras snoozed until {time}", "Tutte le telecamere silenziate fino alle {time}", "Оповещения всех камер отключены до {time}", "所有摄像头已暂停至 {time}"]),
    ("snz.all_everyone_until", ["All cameras snoozed for everyone until {time}", "Tutte le telecamere silenziate per tutti fino alle {time}", "Оповещения всех камер отключены для всех до {time}", "所有摄像头已对所有人暂停至 {time}"]),
    ("snz.everyone_by", ["For everyone · {user}", "Per tutti · {user}", "Для всех · {user}", "对所有人 · {user}"]),
    // the section
    ("al.lead", ["Alerts tell you on your phone when a camera sees something. Here are the alerts sent, your snoozes and, for administrators, the rules.", "Gli avvisi ti informano sul telefono quando una telecamera vede qualcosa. Qui trovi gli avvisi inviati, le tue pause e, per gli amministratori, le regole.", "Оповещения сообщают на телефон, когда камера что-то замечает. Здесь — отправленные оповещения, ваши паузы и, для администраторов, правила.", "摄像头检测到情况时，警报会通知到您的手机。这里列出已发送的警报、您的暂停设置，以及（管理员可见的）规则。"]),
    ("al.snoozes", ["Snoozed now", "Silenziate ora", "Сейчас отключены", "当前已暂停"]),
    ("al.snoozes.none", ["No camera is snoozed: alerts arrive as usual.", "Nessuna telecamera è silenziata: gli avvisi arrivano come sempre.", "Ни одна камера не отключена: оповещения приходят как обычно.", "没有摄像头被暂停：警报照常发送。"]),
    ("al.all_cameras", ["All cameras", "Tutte le telecamere", "Все камеры", "所有摄像头"]),
    ("al.camera", ["Camera", "Telecamera", "Камера", "摄像头"]),
    ("al.history", ["Alerts sent", "Avvisi inviati", "Отправленные оповещения", "已发送的警报"]),
    ("al.history.none", ["No alerts yet.", "Ancora nessun avviso.", "Оповещений пока нет.", "还没有警报。"]),
    ("al.st.pending", ["Waiting", "In attesa", "Ожидает", "等待中"]),
    ("al.st.sent", ["Sent", "Inviato", "Отправлено", "已发送"]),
    ("al.st.sent_to", ["Sent to {n}", "Inviato a {n}", "Отправлено: {n}", "已发送给 {n} 人"]),
    ("al.st.snoozed", ["Snoozed", "Silenziato", "Пауза", "已暂停"]),
    ("al.st.no_recipients", ["Nobody to send to", "Nessun destinatario", "Нет получателей", "无接收人"]),
    ("al.st.expired", ["Not sent (NAS service down)", "Non inviato (servizio del NAS fermo)", "Не отправлено (служба NAS не работала)", "未发送（NAS 服务未运行）"]),
    ("al.st.other", ["Unknown", "Sconosciuto", "Неизвестно", "未知"]),
    ("al.rule_gone", ["Deleted rule", "Regola eliminata", "Удалённое правило", "已删除的规则"]),
    ("al.more", ["+{n} more", "+{n} altri", "ещё +{n}", "另有 +{n} 个"]),
    ("al.resent_n", ["sent again {n}×", "reinviato {n}×", "отправлено повторно {n}×", "已重发 {n} 次"]),
    ("al.open", ["Open", "Apri", "Открыть", "打开"]),
    ("al.open_at", ["Open this moment of {camera} in the timeline", "Apri questo momento di {camera} nella cronologia", "Открыть этот момент камеры {camera} в хронологии", "在时间线中打开 {camera} 的这一时刻"]),
    ("al.resend", ["Send again", "Invia di nuovo", "Отправить ещё раз", "再次发送"]),
    ("al.sending", ["Sending…", "Invio…", "Отправка…", "正在发送…"]),
    ("al.resent", ["Sent again.", "Inviato di nuovo.", "Отправлено ещё раз.", "已再次发送。"]),
    // rules
    ("al.rules", ["Rules", "Regole", "Правила", "规则"]),
    ("al.rules.lead", ["A rule says which events of which cameras send an alert, when, and to whom.", "Una regola stabilisce quali eventi di quali telecamere inviano un avviso, quando e a chi.", "Правило определяет, какие события каких камер отправляют оповещение, когда и кому.", "规则决定哪些摄像头的哪些事件在何时向谁发送警报。"]),
    ("al.rules.none", ["No rules: no alerts are sent.", "Nessuna regola: non viene inviato alcun avviso.", "Правил нет: оповещения не отправляются.", "没有规则：不会发送任何警报。"]),
    ("al.rule.add", ["Add rule", "Aggiungi regola", "Добавить правило", "添加规则"]),
    ("al.rule.add_title", ["New alert rule", "Nuova regola di avviso", "Новое правило оповещений", "新建警报规则"]),
    ("al.rule.edit", ["Edit", "Modifica", "Изменить", "编辑"]),
    ("al.rule.edit_title", ["Edit alert rule", "Modifica regola di avviso", "Изменить правило оповещений", "编辑警报规则"]),
    ("al.rule.delete", ["Delete", "Elimina", "Удалить", "删除"]),
    ("al.rule.delete_q", ["Delete this rule?", "Eliminare questa regola?", "Удалить это правило?", "删除此规则？"]),
    ("al.rule.default", ["Default", "Predefinita", "По умолчанию", "默认"]),
    ("al.rule.enabled_for", ["Rule {name} on", "Regola {name} attiva", "Правило {name} включено", "规则 {name} 已启用"]),
    ("al.any_event", ["Any event", "Qualsiasi evento", "Любое событие", "任何事件"]),
    ("al.always", ["Always", "Sempre", "Всегда", "始终"]),
    ("al.every_day", ["Every day", "Ogni giorno", "Каждый день", "每天"]),
    ("al.all_day", ["all day", "tutto il giorno", "весь день", "全天"]),
    ("al.each_event", ["at the first event", "al primo evento", "при первом событии", "首个事件即触发"]),
    ("al.n_in_t", ["{n} events within {time}", "{n} eventi entro {time}", "{n} событий за {time}", "{time} 内 {n} 个事件"]),
    ("al.pause", ["then quiet for {time}", "poi pausa di {time}", "затем пауза {time}", "随后静默 {time}"]),
    ("al.no_pause", ["no pause", "nessuna pausa", "без паузы", "不静默"]),
    ("al.aud.admins", ["Administrators", "Amministratori", "Администраторы", "管理员"]),
    ("al.aud.everyone", ["Everyone with the alerts permission on the camera", "Tutti quelli con il permesso avvisi sulla telecamera", "Все, у кого есть право на оповещения этой камеры", "拥有该摄像头警报权限的所有人"]),
    ("al.push", ["Push to the rynas app", "Notifica push all'app rynas", "Push-уведомление в приложение rynas", "推送到 rynas 应用"]),
    ("al.notify", ["Also the other notification targets (e-mail and others)", "Anche gli altri canali di notifica (e-mail e altri)", "Также другие каналы уведомлений (e-mail и другие)", "同时发送到其他通知渠道（电子邮件等）"]),
    ("al.to", ["{how} → {who}", "{how} → {who}", "{how} → {who}", "{how} → {who}"]),
    ("al.history_only", ["Kept in the list only (no push, no other targets)", "Solo nell'elenco (nessuna notifica push né altri canali)", "Только в списке (без push и других каналов)", "仅记录在列表中（不推送，也不发往其他渠道）"]),
    // the rule dialog
    ("al.f.name", ["Name", "Nome", "Название", "名称"]),
    ("al.f.enabled", ["Rule on", "Regola attiva", "Правило включено", "启用规则"]),
    ("al.f.kinds", ["Events", "Eventi", "События", "事件"]),
    ("al.f.kinds.help", ["None ticked: any event (not video loss).", "Nessuna spunta: qualsiasi evento (esclusa la perdita video).", "Ничего не отмечено: любое событие (кроме потери видео).", "不勾选：任何事件（视频丢失除外）。"]),
    ("al.f.cameras", ["Cameras", "Telecamere", "Камеры", "摄像头"]),
    ("al.f.cameras.help", ["None ticked: every camera, also the ones added later.", "Nessuna spunta: tutte le telecamere, anche quelle aggiunte in seguito.", "Ничего не отмечено: все камеры, в том числе добавленные позже.", "不勾选：所有摄像头，包括以后添加的。"]),
    ("al.f.when", ["When", "Quando", "Когда", "时间"]),
    ("al.f.scheduled", ["On these days and hours", "In questi giorni e orari", "В эти дни и часы", "在以下日期和时段"]),
    ("al.f.from", ["From", "Dalle", "С", "从"]),
    ("al.f.to", ["To", "Alle", "До", "至"]),
    ("al.f.hours.help", ["Times of the NAS. The same time twice: the whole day; an end before the start: until the next morning.", "Orari del NAS. Stessa ora due volte: tutto il giorno; una fine prima dell'inizio: fino al mattino dopo.", "Время NAS. Одинаковое время: весь день; конец раньше начала: до следующего утра.", "使用 NAS 的时间。两个时间相同：全天；结束早于开始：持续到次日早上。"]),
    ("al.f.count", ["Alert after", "Avviso dopo", "Оповещать после", "触发条件"]),
    ("al.f.events", ["events", "eventi", "событий", "个事件"]),
    ("al.f.window", ["Within", "Entro", "В течение", "时间范围"]),
    ("al.f.seconds", ["seconds", "secondi", "секунд", "秒"]),
    ("al.f.cooldown", ["Then quiet for", "Poi pausa di", "Затем пауза", "随后静默"]),
    ("al.f.flood.help", ["Events during the pause do not send another alert: they are counted in the last one.", "Gli eventi durante la pausa non inviano un altro avviso: vengono contati nell'ultimo.", "События во время паузы не отправляют новое оповещение: они учитываются в последнем.", "静默期间的事件不会再次发送警报，而是计入上一条警报。"]),
    ("al.f.audience", ["Who gets it", "Chi lo riceve", "Кто получает", "接收人"]),
    ("al.f.users", ["Users (comma-separated)", "Utenti (separati da virgola)", "Пользователи (через запятую)", "用户（用逗号分隔）"]),
    ("al.f.groups", ["Groups (comma-separated)", "Gruppi (separati da virgola)", "Группы (через запятую)", "用户组（用逗号分隔）"]),
    ("al.f.audience.help", ["Only people with the alerts permission on the camera get its alerts.", "Ricevono gli avvisi di una telecamera solo le persone con il permesso avvisi su di essa.", "Оповещения камеры получают только те, у кого есть право на её оповещения.", "只有拥有该摄像头警报权限的人才会收到它的警报。"]),
    ("al.f.how", ["How", "Come", "Как", "方式"]),
    ("al.f.notify.help", ["Other targets get the camera's name and a link, never the picture.", "Gli altri canali ricevono il nome della telecamera e un link, mai l'immagine.", "Другие каналы получают название камеры и ссылку, но не изображение.", "其他渠道只收到摄像头名称和链接，不含图片。"]),
    ("al.err.name", ["Enter a name of 1 to 80 characters.", "Inserisci un nome da 1 a 80 caratteri.", "Введите название длиной от 1 до 80 символов.", "请输入 1 到 80 个字符的名称。"]),
    ("al.err.count", ["Enter a number of events from 1 to 100.", "Inserisci un numero di eventi da 1 a 100.", "Введите число событий от 1 до 100.", "请输入 1 到 100 之间的事件数。"]),
    ("al.err.window", ["Enter a time from 1 to 3600 seconds.", "Inserisci un tempo da 1 a 3600 secondi.", "Введите время от 1 до 3600 секунд.", "请输入 1 到 3600 秒之间的时间。"]),
    ("al.err.cooldown", ["Enter a pause from 0 to 86400 seconds.", "Inserisci una pausa da 0 a 86400 secondi.", "Введите паузу от 0 до 86400 секунд.", "请输入 0 到 86400 秒之间的静默时间。"]),
    ("al.err.days", ["Tick at least one day.", "Spunta almeno un giorno.", "Отметьте хотя бы один день.", "请至少勾选一天。"]),
    ("al.err.time", ["Enter both times.", "Inserisci entrambi gli orari.", "Введите оба времени.", "请输入两个时间。"]),
    ("al.err.audience", ["Choose who gets the push.", "Scegli chi riceve la notifica push.", "Выберите, кто получает push-уведомление.", "请选择推送的接收人。"]),
    ("al.err.how", ["Choose the push, the other targets or both.", "Scegli la notifica push, gli altri canali o entrambi.", "Выберите push-уведомление, другие каналы или и то, и другое.", "请选择推送、其他渠道或两者。"]),
    ("al.err.what", ["Choose camera events, a camera problem or both.", "Scegli gli eventi delle telecamere, un problema delle telecamere o entrambi.", "Выберите события камер, проблему камеры или и то, и другое.", "请选择摄像头事件、摄像头故障或两者。"]),
    ("al.err.offline_min", ["Enter a time from 1 to 1440 minutes.", "Inserisci un tempo da 1 a 1440 minuti.", "Введите время от 1 до 1440 минут.", "请输入 1 到 1440 分钟之间的时间。"]),
    ("al.f.what", ["What sends an alert", "Cosa invia un avviso", "Что отправляет оповещение", "触发警报的情况"]),
    ("al.f.camera_events", ["Camera events (motion, line crossing, …)", "Eventi delle telecamere (movimento, linea attraversata, …)", "События камер (движение, пересечение линии, …)", "摄像头事件（移动、越线等）"]),
    ("al.f.offline", ["The camera is unreachable for", "La telecamera non è raggiungibile per", "Камера недоступна в течение", "摄像头无法连接达"]),
    ("al.f.minutes", ["minutes, and when it is back", "minuti, e quando torna", "минут, и когда она снова доступна", "分钟，以及恢复时"]),
    ("al.f.disk_full", ["Recording stopped because the volume is full", "La registrazione si è fermata perché il volume è pieno", "Запись остановлена, потому что том заполнен", "因卷已满而停止录像"]),
    ("al.f.problems.help", ["A camera problem sends one alert when it starts and, for an unreachable camera, one when it is back; at any hour, without a pause.", "Un problema di una telecamera invia un avviso quando inizia e, per una telecamera non raggiungibile, uno quando torna; a qualsiasi ora, senza pausa.", "Проблема камеры отправляет одно оповещение при её начале и, для недоступной камеры, ещё одно, когда она снова доступна; в любое время, без паузы.", "摄像头故障开始时发送一条警报；摄像头无法连接时，恢复后再发送一条；不受时段限制，也没有静默期。"]),
    ("al.pb.offline", ["Unreachable", "Non raggiungibile", "Недоступна", "无法连接"]),
    ("al.pb.offline_for", ["Unreachable for {time}", "Non raggiungibile per {time}", "Недоступна {time}", "无法连接达 {time}"]),
    ("al.pb.online", ["Back online", "Di nuovo raggiungibile", "Снова доступна", "已恢复在线"]),
    ("al.pb.disk_full", ["Recording stopped: volume full", "Registrazione ferma: volume pieno", "Запись остановлена: том заполнен", "录像已停止：卷已满"]),
    // counts above the event list
    ("cnt.title_days", ["{n} events in 14 days", "{n} eventi in 14 giorni", "Событий за 14 дней: {n}", "14 天内 {n} 个事件"]),
    ("cnt.title_weeks", ["{n} events in 12 weeks", "{n} eventi in 12 settimane", "Событий за 12 недель: {n}", "12 周内 {n} 个事件"]),
    ("cnt.period", ["Period", "Periodo", "Период", "时间段"]),
    ("cnt.days", ["14 days", "14 giorni", "14 дней", "14 天"]),
    ("cnt.weeks", ["12 weeks", "12 settimane", "12 недель", "12 周"]),
    ("cnt.week_of", ["Week of {day}", "Settimana del {day}", "Неделя с {day}", "{day} 所在周"]),
    ("cnt.clips", ["{n} events", "{n} eventi", "событий: {n}", "{n} 个事件"]),
    ("cnt.alerts", ["{n} alerts", "{n} avvisi", "оповещений: {n}", "{n} 条警报"]),
    ("cnt.unreviewed", ["{n} not reviewed", "{n} da rivedere", "непросмотренных: {n}", "{n} 个未查看"]),
    // MQTT / Home Assistant
    ("mq.title", ["MQTT / Home Assistant", "MQTT / Home Assistant", "MQTT / Home Assistant", "MQTT / Home Assistant"]),
    ("mq.lead", ["Sends motion, snapshots and the last event of each camera to an MQTT broker; Home Assistant finds the cameras by itself and can change the recording mode.", "Invia movimento, istantanee e l'ultimo evento di ogni telecamera a un broker MQTT; Home Assistant trova le telecamere da solo e può cambiare la modalità di registrazione.", "Отправляет движение, снимки и последнее событие каждой камеры на MQTT-брокер; Home Assistant сам находит камеры и может менять режим записи.", "将每个摄像头的移动、快照和最新事件发送到 MQTT 代理；Home Assistant 会自动发现摄像头，并可更改录像模式。"]),
    ("mq.state", ["Connection", "Connessione", "Подключение", "连接"]),
    ("mq.st.off", ["Off", "Disattivata", "Выключено", "已关闭"]),
    ("mq.st.connecting", ["Connecting…", "Connessione in corso…", "Подключение…", "正在连接…"]),
    ("mq.st.connected", ["Connected", "Connessa", "Подключено", "已连接"]),
    ("mq.st.error", ["Error", "Errore", "Ошибка", "错误"]),
    ("mq.since", ["Since", "Da", "С", "自"]),
    ("mq.error", ["Last error", "Ultimo errore", "Последняя ошибка", "最近错误"]),
    ("mq.published", ["Messages sent", "Messaggi inviati", "Отправлено сообщений", "已发送消息"]),
    ("mq.enabled", ["Connect to the broker", "Collegati al broker", "Подключаться к брокеру", "连接到代理"]),
    ("mq.host", ["Broker address", "Indirizzo del broker", "Адрес брокера", "代理地址"]),
    ("mq.port", ["Port", "Porta", "Порт", "端口"]),
    ("mq.tls", ["Encrypted connection (TLS)", "Connessione cifrata (TLS)", "Шифрованное подключение (TLS)", "加密连接（TLS）"]),
    ("mq.user", ["User name", "Nome utente", "Имя пользователя", "用户名"]),
    ("mq.base", ["Topic prefix", "Prefisso dei topic", "Префикс топиков", "主题前缀"]),
    ("mq.discovery", ["Home Assistant discovery", "Rilevamento automatico di Home Assistant", "Автообнаружение Home Assistant", "Home Assistant 自动发现"]),
    ("mq.prefix", ["Discovery prefix", "Prefisso di rilevamento", "Префикс обнаружения", "发现前缀"]),
    ("mq.snapshots", ["Send snapshots (camera pictures)", "Invia istantanee (immagini delle telecamere)", "Отправлять снимки (изображения камер)", "发送快照（摄像头图片）"]),
    ("mq.pw", ["Broker password", "Password del broker", "Пароль брокера", "代理密码"]),
    ("mq.pw.set", ["Set", "Impostata", "Задан", "已设置"]),
    ("mq.pw.unset", ["Not set", "Non impostata", "Не задан", "未设置"]),
    ("mq.pw.help", ["Kept sealed on the NAS; it is never shown again.", "Conservata cifrata sul NAS; non viene più mostrata.", "Хранится в зашифрованном виде на NAS и больше не показывается.", "密码加密保存在 NAS 上，不会再次显示。"]),
    ("mq.pw.new", ["Password", "Password", "Пароль", "密码"]),
    ("mq.pw.replace", ["New password to replace it", "Nuova password per sostituirla", "Новый пароль для замены", "输入新密码以替换"]),
    ("mq.pw.save", ["Save password", "Salva password", "Сохранить пароль", "保存密码"]),
    ("mq.pw.saved", ["Password saved.", "Password salvata.", "Пароль сохранён.", "密码已保存。"]),
    ("mq.pw.removed", ["Password removed.", "Password rimossa.", "Пароль удалён.", "密码已移除。"]),
    ("mq.err.host", ["Enter the broker's address (a name or an IP address, no spaces).", "Inserisci l'indirizzo del broker (un nome o un indirizzo IP, senza spazi).", "Введите адрес брокера (имя или IP-адрес, без пробелов).", "请输入代理地址（主机名或 IP 地址，不含空格）。"]),
    ("mq.err.port", ["Enter a port from 1 to 65535.", "Inserisci una porta da 1 a 65535.", "Введите порт от 1 до 65535.", "请输入 1 到 65535 之间的端口。"]),
    ("mq.err.topic", ["Enter a topic prefix without + or #.", "Inserisci un prefisso di topic senza + o #.", "Введите префикс топика без + и #.", "请输入不含 + 或 # 的主题前缀。"]),
    // webhooks
    ("wh.title", ["Webhooks", "Webhook", "Веб-хуки", "Webhook"]),
    ("wh.lead", ["Another system (a doorbell, an alarm panel, a home automation) can start an event of a camera by calling a secret address.", "Un altro sistema (un campanello, una centrale d'allarme, una domotica) può avviare un evento di una telecamera chiamando un indirizzo segreto.", "Другая система (дверной звонок, охранная панель, умный дом) может создать событие камеры, обратившись по секретному адресу.", "其他系统（门铃、报警面板、家庭自动化）可通过调用一个秘密地址来触发摄像头事件。"]),
    ("wh.none", ["No webhooks yet.", "Ancora nessun webhook.", "Веб-хуков пока нет.", "还没有 Webhook。"]),
    ("wh.created", ["created {when}", "creato il {when}", "создан {when}", "创建于 {when}"]),
    ("wh.used", ["used {n}×, last {when}", "usato {n}×, l'ultima {when}", "использован {n}×, последний раз {when}", "已使用 {n} 次，最近 {when}"]),
    ("wh.unused", ["never used", "mai usato", "ни разу не использован", "从未使用"]),
    ("wh.delete", ["Delete", "Elimina", "Удалить", "删除"]),
    ("wh.delete_q", ["Delete it? Its address stops working.", "Eliminarlo? Il suo indirizzo smette di funzionare.", "Удалить? Его адрес перестанет работать.", "删除？其地址将失效。"]),
    ("wh.add", ["Add a webhook", "Aggiungi un webhook", "Добавить веб-хук", "添加 Webhook"]),
    ("wh.name", ["Name", "Nome", "Название", "名称"]),
    ("wh.camera", ["Camera", "Telecamera", "Камера", "摄像头"]),
    ("wh.pick_camera", ["Choose a camera", "Scegli una telecamera", "Выберите камеру", "选择摄像头"]),
    ("wh.kind", ["Event", "Evento", "Событие", "事件"]),
    ("wh.add_do", ["Create address", "Crea indirizzo", "Создать адрес", "创建地址"]),
    ("wh.err.name", ["Enter a name of 1 to 80 characters.", "Inserisci un nome da 1 a 80 caratteri.", "Введите название длиной от 1 до 80 символов.", "请输入 1 到 80 个字符的名称。"]),
    ("wh.err.camera", ["Choose a camera.", "Scegli una telecamera.", "Выберите камеру.", "请选择摄像头。"]),
    ("wh.created_title", ["Webhook address", "Indirizzo del webhook", "Адрес веб-хука", "Webhook 地址"]),
    ("wh.once", ["Copy it now: it is shown only this once. If you lose it, delete the webhook and create a new one.", "Copialo ora: viene mostrato solo questa volta. Se lo perdi, elimina il webhook e creane uno nuovo.", "Скопируйте его сейчас: он показывается только один раз. Если потеряете, удалите веб-хук и создайте новый.", "请立即复制：它只显示这一次。如果丢失，请删除此 Webhook 并新建一个。"]),
    ("wh.url", ["Address", "Indirizzo", "Адрес", "地址"]),
    ("wh.howto", ["Send a POST request to it; the body {\"active\": false} ends a held event.", "Invia una richiesta POST a questo indirizzo; il corpo {\"active\": false} termina un evento in corso.", "Отправьте на него POST-запрос; тело {\"active\": false} завершает длящееся событие.", "向该地址发送 POST 请求；请求体 {\"active\": false} 可结束持续中的事件。"]),
    ("wh.copy", ["Copy", "Copia", "Копировать", "复制"]),
    ("wh.copied", ["Copied.", "Copiato.", "Скопировано.", "已复制。"]),
    ("wh.copy_failed", ["The browser did not allow copying: select the address and copy it.", "Il browser non ha consentito la copia: seleziona l'indirizzo e copialo.", "Браузер не разрешил копирование: выделите адрес и скопируйте его.", "浏览器不允许复制：请选中地址后手动复制。"]),
    ("wh.done", ["Done", "Fatto", "Готово", "完成"]),
];

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: &[&str] = &[
        "title", "back", "nav.live", "nav.timeline", "nav.events", "nav.alerts", "nav.cameras", "nav.settings", "loading", "missing", "error", "retry",
        "empty.title", "empty.text",
    ];

    #[test]
    fn every_language_has_every_key() {
        for k in KEYS {
            assert!(en(k).is_some(), "en {k}");
            assert!(it(k).is_some(), "it {k}");
            assert!(ru(k).is_some(), "ru {k}");
            assert!(zh(k).is_some(), "zh {k}");
        }
        assert_eq!(text("it-IT", "nav.cameras"), "Telecamere");
        assert_eq!(text("zh-CN", "nav.cameras"), "摄像头");
        assert_eq!(text("pl", "nav.cameras"), "Cameras");
        assert_eq!(text("en", "nope"), "");
    }

    /// Every key the sources use is in the table above.
    #[test]
    fn used_keys_are_listed() {
        let src = include_str!("lib.rs");
        for (i, _) in src.match_indices("t(\"") {
            let key = &src[i + 3..];
            let key = &key[..key.find('"').unwrap()];
            assert!(KEYS.contains(&key), "{key}");
        }
        for s in crate::Section::ALL {
            assert!(KEYS.contains(&s.key()));
        }
    }

    /// V1: every key the Cameras and Settings views use has a text, once, with the same
    /// placeholders in every language.
    #[test]
    fn v1_keys_are_listed_once_with_the_same_placeholders() {
        let known = |k: &str| KEYS.contains(&k) || rows().any(|(x, _)| *x == k);
        for src in [include_str!("cameras.rs"), include_str!("wizard.rs"), include_str!("camera_page.rs"), include_str!("api.rs"), include_str!("live.rs")] {
            for pat in ["t(\"", "tf(\"", "=> \"", "(\""] {
                for (i, _) in src.match_indices(pat) {
                    let key = &src[i + pat.len()..];
                    let key = &key[..key.find('"').unwrap_or(0)];
                    let looks_like_key = key.contains('.') && key.chars().all(|c| c.is_ascii_lowercase() || c == '.' || c == '_') && !key.starts_with('.');
                    // `t("` of `port("")` is not a text
                    let call = pat.starts_with('t') && !src[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
                    if call || looks_like_key {
                        assert!(known(key), "{key}");
                    }
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        for (k, l) in V1 {
            assert!(seen.insert(*k), "twice: {k}");
            assert!(!KEYS.contains(k), "already in the V0 table: {k}");
            let marks = |s: &str| {
                let mut v: Vec<String> = s.match_indices('{').map(|(i, _)| s[i..].split('}').next().unwrap_or("").to_string()).collect();
                v.sort();
                v
            };
            for s in &l[1..] {
                assert!(!s.is_empty(), "{k}");
                assert_eq!(marks(s), marks(l[0]), "{k}");
            }
        }
        assert_eq!(text("it", "cams.add"), "Aggiungi telecamera");
        assert_eq!(text("zh-CN", "walk.title"), "走动测试");
        assert_eq!(text("pl", "walk.title"), "Walk test");
    }
}

/// V2 (work package U): the keys of the Events section and the recordings location.
#[cfg(test)]
mod v2_tests {
    use super::*;

    #[test]
    fn v2_keys_are_listed() {
        let known = |k: &str| rows().any(|(x, _)| *x == k) || en(k).is_some();
        for src in [include_str!("events.rs"), include_str!("storage.rs")] {
            for pat in ["t(\"", "tf(\"", "=> \"", "(\""] {
                for (i, _) in src.match_indices(pat) {
                    let key = &src[i + pat.len()..];
                    let key = &key[..key.find('"').unwrap_or(0)];
                    let looks_like_key = key.contains('.') && key.chars().all(|c| c.is_ascii_lowercase() || c == '.' || c == '_') && !key.starts_with('.');
                    let call = pat.starts_with('t') && !src[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
                    if call || looks_like_key {
                        assert!(known(key), "{key}");
                    }
                }
            }
        }
        for k in ["kind.manual", "camerr.no_storage", "camerr.stream_failed", "camerr.disk_full"] {
            assert!(V1.iter().any(|(x, _)| *x == k), "{k}");
        }
        assert_eq!(text("it", "ev.download"), "Scarica");
    }
}

/// V3 (work package U): the keys of the live player.
#[cfg(test)]
mod v3_tests {
    use super::*;

    #[test]
    fn v3_keys_are_listed() {
        let known = |k: &str| rows().any(|(x, _)| *x == k) || en(k).is_some();
        for src in [include_str!("player.rs"), include_str!("live.rs"), include_str!("cameras.rs")] {
            for pat in ["t(\"", "tf(\"", "=> \"", "(\""] {
                for (i, _) in src.match_indices(pat) {
                    let key = &src[i + pat.len()..];
                    let key = &key[..key.find('"').unwrap_or(0)];
                    let looks_like_key = key.contains('.') && key.chars().all(|c| c.is_ascii_lowercase() || c == '.' || c == '_') && !key.starts_with('.');
                    let call = pat.starts_with('t') && !src[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
                    if call || looks_like_key {
                        assert!(known(key), "{key}");
                    }
                }
            }
        }
        assert_eq!(text("it", "live.enlarge"), "Ingrandisci");
        assert_eq!(text("pl", "rec.go"), "Start");
    }
}

/// V4 (work package U): the keys of the Timeline screen, once, in every language, with the
/// same placeholders.
#[cfg(test)]
mod v4_tests {
    use super::*;

    #[test]
    fn v4_keys_are_listed_once_with_the_same_placeholders() {
        let known = |k: &str| rows().any(|(x, _)| *x == k) || en(k).is_some();
        let sources = [
            include_str!("timeline.rs"),
            include_str!("lanes.rs"),
            include_str!("playback.rs"),
            include_str!("scrub.rs"),
            include_str!("calendar.rs"),
            include_str!("shortcuts.rs"),
            include_str!("export.rs"),
            include_str!("events.rs"),
            include_str!("zone.rs"),
            include_str!("live.rs"),
        ];
        for src in sources {
            for pat in ["t(\"", "tf(\"", "=> \"", "(\"", "title=\""] {
                for (i, _) in src.match_indices(pat) {
                    let key = &src[i + pat.len()..];
                    let key = &key[..key.find('"').unwrap_or(0)];
                    let looks_like_key = key.contains('.') && key.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_') && !key.starts_with('.');
                    let call = pat.starts_with('t') && !pat.starts_with("title") && !src[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
                    if call || looks_like_key {
                        assert!(known(key), "{key}");
                    }
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        for (k, l) in V4 {
            assert!(seen.insert(*k), "twice: {k}");
            assert!(!V1.iter().any(|(x, _)| x == k) && en(k).is_none(), "already listed: {k}");
            let marks = |s: &str| {
                let mut v: Vec<String> = s.match_indices('{').map(|(i, _)| s[i..].split('}').next().unwrap_or("").to_string()).collect();
                v.sort();
                v
            };
            for s in l {
                assert!(!s.is_empty(), "{k}");
                assert_eq!(marks(s), marks(l[0]), "{k}");
            }
        }
        assert_eq!(text("it", "tl.last24"), "Ultime 24 ore");
        assert_eq!(text("zh-CN", "tl.today"), "今天");
        assert_eq!(text("pl", "tl.keys.title"), "Keyboard shortcuts");
    }
}

/// V5 (work package U): the keys of alerts, snoozes, counts, MQTT and webhooks, once, in every
/// language, with the same placeholders.
#[cfg(test)]
mod v5_tests {
    use super::*;

    #[test]
    fn v5_keys_are_listed_once_with_the_same_placeholders() {
        let known = |k: &str| rows().any(|(x, _)| *x == k) || en(k).is_some();
        for src in [include_str!("alerts.rs"), include_str!("counts.rs"), include_str!("integrations.rs")] {
            for pat in ["t(\"", "tf(\"", "=> \"", "(\"", "Some(\""] {
                for (i, _) in src.match_indices(pat) {
                    let key = &src[i + pat.len()..];
                    let key = &key[..key.find('"').unwrap_or(0)];
                    let looks_like_key = key.contains('.') && key.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_') && !key.starts_with('.');
                    let call = pat.starts_with('t') && !src[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
                    if call || looks_like_key {
                        assert!(known(key), "{key}");
                    }
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        for (k, l) in V5 {
            assert!(seen.insert(*k), "twice: {k}");
            assert!(!V1.iter().chain(V4.iter()).any(|(x, _)| x == k) && en(k).is_none(), "already listed: {k}");
            let marks = |s: &str| {
                let mut v: Vec<String> = s.match_indices('{').map(|(i, _)| s[i..].split('}').next().unwrap_or("").to_string()).collect();
                v.sort();
                v
            };
            for s in l {
                assert!(!s.is_empty(), "{k}");
                assert_eq!(marks(s), marks(l[0]), "{k}");
            }
        }
        for p in rynas_api_types::surveillance::SnoozePreset::ALL {
            assert!(known(crate::alerts::preset_key(p)));
        }
        assert_eq!(text("it", "nav.alerts"), "Avvisi");
        assert_eq!(text("zh-CN", "snz.h1"), "1 小时");
        assert_eq!(text("pl", "al.resend"), "Send again");
    }
}

/// The recordings space (2026-12-15): every key once, in every language, with the same
/// placeholders, and every key the views use listed.
#[cfg(test)]
mod space_tests {
    use super::*;

    #[test]
    fn space_keys_are_listed_once_with_the_same_placeholders() {
        let known = |k: &str| rows().any(|(x, _)| *x == k) || en(k).is_some();
        for src in [include_str!("storage.rs"), include_str!("camera_page.rs"), include_str!("alerts.rs"), include_str!("timeline.rs"), include_str!("cameras.rs")] {
            for pat in ["t(\"", "tf(\""] {
                for (i, _) in src.match_indices(pat) {
                    let key = &src[i + pat.len()..];
                    let key = &key[..key.find('"').unwrap_or(0)];
                    let call = !src[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
                    if call && !key.is_empty() {
                        assert!(known(key), "{key}");
                    }
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        for (k, l) in SPACE {
            assert!(seen.insert(*k), "twice: {k}");
            assert!(!V1.iter().chain(V4.iter()).chain(V5.iter()).any(|(x, _)| x == k) && en(k).is_none(), "already listed: {k}");
            let marks = |s: &str| {
                let mut v: Vec<String> = s.match_indices('{').map(|(i, _)| s[i..].split('}').next().unwrap_or("").to_string()).collect();
                v.sort();
                v
            };
            for s in l {
                assert!(!s.is_empty(), "{k}");
                assert_eq!(marks(s), marks(l[0]), "{k}");
            }
        }
        for k in ["store.err.margin", "store.err.cap", "set.limit.delete", "set.limit.stop", "al.pb.rotation", "al.pb.limit_reached", "camerr.limit_reached"] {
            assert!(known(k), "{k}");
        }
        assert_eq!(text("it", "set.limit.stop"), "Ferma la registrazione");
        let mut seen = std::collections::HashSet::new();
        for (k, l) in RESTART {
            assert!(seen.insert(*k), "twice: {k}");
            assert!(!V1.iter().chain(V4.iter()).chain(V5.iter()).chain(SPACE.iter()).any(|(x, _)| x == k) && en(k).is_none(), "already listed: {k}");
            let marks = |s: &str| {
                let mut v: Vec<String> = s.match_indices('{').map(|(i, _)| s[i..].split('}').next().unwrap_or("").to_string()).collect();
                v.sort();
                v
            };
            for s in l {
                assert!(!s.is_empty(), "{k}");
                assert_eq!(marks(s), marks(l[0]), "{k}");
            }
        }
        assert_eq!(text("it", "rs.button"), "Riavvia la telecamera");
    }
}
