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
    found.or_else(|| en(key)).unwrap_or("")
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

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: &[&str] = &[
        "title", "back", "nav.live", "nav.timeline", "nav.events", "nav.cameras", "nav.settings", "loading", "missing", "error", "retry",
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
}
