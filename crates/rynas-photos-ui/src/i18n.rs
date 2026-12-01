//! Texts of the Photos interface in the shell's language (the `lang` the shell sets on the page),
//! American English when a language has no text. Dates and numbers come from the browser
//! (`Intl`), in the same language.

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
        "nav.timeline" => "Timeline",
        "nav.folders" => "Folders",
        "nav.albums" => "Albums",
        "nav.people" => "People",
        "nav.places" => "Places",
        "nav.favorites" => "Favorites",
        "nav.archive" => "Archive",
        "nav.trash" => "Trash",
        "space.all" => "All",
        "space.mine" => "Mine",
        "space.shared" => "Shared",
        "layout.square" => "Squares",
        "layout.shape" => "Real shape",
        "soon" => "Coming in a later version.",
        "empty" => "No photos yet. Photos copied into your Photos folder, or into a shared library, appear here by themselves.",
        "missing" => "The Photos plugin is not installed or not running.",
        "error" => "The photos could not be loaded.",
        "retry" => "Try again",
        "items" => "items",
        "back" => "Back to rynas",
        "close" => "Close",
        "download" => "Download the original",
        "info" => "Details",
        "prev" => "Previous",
        "next" => "Next",
        "info.date" => "Taken",
        "info.file" => "File",
        "info.size" => "Size",
        "info.dimensions" => "Dimensions",
        "info.camera" => "Camera",
        "info.lens" => "Lens",
        "info.exposure" => "Exposure",
        "info.place" => "Place",
        "info.stack" => "In the stack",
        _ => return None,
    })
}

fn it(key: &str) -> Option<&'static str> {
    Some(match key {
        "nav.timeline" => "Cronologia",
        "nav.folders" => "Cartelle",
        "nav.albums" => "Album",
        "nav.people" => "Persone",
        "nav.places" => "Luoghi",
        "nav.favorites" => "Preferiti",
        "nav.archive" => "Archivio",
        "nav.trash" => "Cestino",
        "space.all" => "Tutte",
        "space.mine" => "Mie",
        "space.shared" => "Condivise",
        "layout.square" => "Quadrati",
        "layout.shape" => "Forma reale",
        "soon" => "In arrivo in una prossima versione.",
        "empty" => "Ancora nessuna foto. Le foto copiate nella tua cartella Photos, o in una libreria condivisa, compaiono qui da sole.",
        "missing" => "Il plugin Foto non è installato o non è in funzione.",
        "error" => "Impossibile caricare le foto.",
        "retry" => "Riprova",
        "items" => "elementi",
        "back" => "Torna a rynas",
        "close" => "Chiudi",
        "download" => "Scarica l'originale",
        "info" => "Dettagli",
        "prev" => "Precedente",
        "next" => "Successiva",
        "info.date" => "Scattata",
        "info.file" => "File",
        "info.size" => "Dimensione",
        "info.dimensions" => "Risoluzione",
        "info.camera" => "Fotocamera",
        "info.lens" => "Obiettivo",
        "info.exposure" => "Esposizione",
        "info.place" => "Luogo",
        "info.stack" => "Nella pila",
        _ => return None,
    })
}

fn ru(key: &str) -> Option<&'static str> {
    Some(match key {
        "nav.timeline" => "Хронология",
        "nav.folders" => "Папки",
        "nav.albums" => "Альбомы",
        "nav.people" => "Люди",
        "nav.places" => "Места",
        "nav.favorites" => "Избранное",
        "nav.archive" => "Архив",
        "nav.trash" => "Корзина",
        "space.all" => "Все",
        "space.mine" => "Мои",
        "space.shared" => "Общие",
        "layout.square" => "Квадраты",
        "layout.shape" => "Исходная форма",
        "soon" => "Появится в следующей версии.",
        "empty" => "Фото пока нет. Фото, скопированные в вашу папку Photos или в общую библиотеку, появятся здесь сами.",
        "missing" => "Плагин «Фото» не установлен или не запущен.",
        "error" => "Не удалось загрузить фото.",
        "retry" => "Повторить",
        "items" => "элементов",
        "back" => "Назад в rynas",
        "close" => "Закрыть",
        "download" => "Скачать оригинал",
        "info" => "Сведения",
        "prev" => "Предыдущее",
        "next" => "Следующее",
        "info.date" => "Снято",
        "info.file" => "Файл",
        "info.size" => "Размер",
        "info.dimensions" => "Разрешение",
        "info.camera" => "Камера",
        "info.lens" => "Объектив",
        "info.exposure" => "Экспозиция",
        "info.place" => "Место",
        "info.stack" => "В стопке",
        _ => return None,
    })
}

fn zh(key: &str) -> Option<&'static str> {
    Some(match key {
        "nav.timeline" => "时间线",
        "nav.folders" => "文件夹",
        "nav.albums" => "相册",
        "nav.people" => "人物",
        "nav.places" => "地点",
        "nav.favorites" => "收藏",
        "nav.archive" => "归档",
        "nav.trash" => "回收站",
        "space.all" => "全部",
        "space.mine" => "我的",
        "space.shared" => "共享",
        "layout.square" => "方形",
        "layout.shape" => "原始比例",
        "soon" => "将在后续版本中提供。",
        "empty" => "还没有照片。复制到您的 Photos 文件夹或共享图库中的照片会自动显示在这里。",
        "missing" => "照片插件未安装或未运行。",
        "error" => "无法加载照片。",
        "retry" => "重试",
        "items" => "项",
        "back" => "返回 rynas",
        "close" => "关闭",
        "download" => "下载原图",
        "info" => "详细信息",
        "prev" => "上一张",
        "next" => "下一张",
        "info.date" => "拍摄时间",
        "info.file" => "文件",
        "info.size" => "大小",
        "info.dimensions" => "分辨率",
        "info.camera" => "相机",
        "info.lens" => "镜头",
        "info.exposure" => "曝光",
        "info.place" => "地点",
        "info.stack" => "同组",
        _ => return None,
    })
}

/// "July 2024" in the page's language (`m`: `YYYY-MM`).
pub fn month_label(m: &str) -> String {
    let (y, mo) = m.split_once('-').unwrap_or((m, "01"));
    let (y, mo): (u32, u32) = (y.parse().unwrap_or(1970), mo.parse().unwrap_or(1));
    let d = js_sys::Date::new_with_year_month_day(y, mo as i32 - 1, 1);
    let opts = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&opts, &"month".into(), &"long".into());
    let _ = js_sys::Reflect::set(&opts, &"year".into(), &"numeric".into());
    d.to_locale_date_string(&lang(), &opts).as_string().unwrap_or_else(|| m.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_language_has_every_key() {
        let keys = [
            "nav.timeline", "nav.folders", "nav.albums", "nav.people", "nav.places", "nav.favorites", "nav.archive", "nav.trash",
            "space.all", "space.mine", "space.shared", "layout.square", "layout.shape", "soon", "empty", "missing", "error", "retry", "items", "back",
            "close", "download", "info", "prev", "next", "info.date", "info.file", "info.size", "info.dimensions", "info.camera",
            "info.lens", "info.exposure", "info.place", "info.stack",
        ];
        for k in keys {
            assert!(en(k).is_some(), "en {k}");
            assert!(it(k).is_some(), "it {k}");
            assert!(ru(k).is_some(), "ru {k}");
            assert!(zh(k).is_some(), "zh {k}");
        }
        assert_eq!(text("it-IT", "nav.trash"), "Cestino");
        assert_eq!(text("pl", "nav.trash"), "Trash");
    }
}
