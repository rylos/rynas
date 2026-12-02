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
        "act.selection" => "Selection",
        "act.clear" => "Clear the selection",
        "act.selected" => "{n} selected",
        "act.select" => "Select",
        "act.select_day" => "Select this day",
        "act.favorite" => "Favorite",
        "act.unfavorite" => "Unfavorite",
        "act.download" => "Download",
        "act.archive" => "Archive",
        "act.unarchive" => "Unarchive",
        "act.delete" => "Delete",
        "act.delete_forever" => "Delete forever",
        "act.cancel" => "Cancel",
        "act.delete_files" => "Delete {n} files?",
        "act.to_recycle" => "They go to the recycle bin of their shared folder: Files can restore them.",
        "act.no_recycle" => "Some of these shared folders have no recycle bin: those files are deleted for good.",
        "act.read_only" => "You can only view some of these photos: nothing was deleted.",
        "act.failed" => "That did not work. Try again.",
        "act.archived" => "Moved to the archive.",
        "act.unarchived" => "Back in the timeline.",
        "act.deleted" => "Deleting: they leave the library in a moment.",
        "empty.favorites" => "No favorites yet. Select photos and choose Favorite, or press F on an open photo.",
        "empty.archive" => "The archive is empty. Archived photos leave the timeline and stay in their folders.",
        "folders.mine" => "My photos",
        "folders.empty" => "No photos in this folder yet.",
        "folders.gone" => "This folder is not there any more, or you cannot see it.",
        "live" => "Play the motion",
        "zoom" => "Zoom",
        "menu.open" => "Open",
        "menu.new_tab" => "Open in a new tab",
        "menu.select" => "Select",
        "menu.deselect" => "Deselect",
        "menu.folder" => "Show in folder",
        "act.too_many" => "Too many photos at once: select at most 10,000.",
        "act.too_many_download" => "Download at most 1,000 photos at a time.",
        "act.delete_file" => "Delete this file?",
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
        "act.selection" => "Selezione",
        "act.clear" => "Annulla la selezione",
        "act.selected" => "{n} selezionati",
        "act.select" => "Seleziona",
        "act.select_day" => "Seleziona il giorno",
        "act.favorite" => "Preferito",
        "act.unfavorite" => "Togli dai preferiti",
        "act.download" => "Scarica",
        "act.archive" => "Archivia",
        "act.unarchive" => "Togli dall'archivio",
        "act.delete" => "Elimina",
        "act.delete_forever" => "Elimina per sempre",
        "act.cancel" => "Annulla",
        "act.delete_files" => "Eliminare {n} file?",
        "act.to_recycle" => "Finiscono nel cestino della loro cartella condivisa: si ripristinano da File.",
        "act.no_recycle" => "Alcune di queste cartelle condivise non hanno il cestino: quei file vengono eliminati per sempre.",
        "act.read_only" => "Alcune di queste foto puoi solo guardarle: non è stato eliminato niente.",
        "act.failed" => "Non è riuscito. Riprova.",
        "act.archived" => "Spostate nell'archivio.",
        "act.unarchived" => "Tornate nella timeline.",
        "act.deleted" => "Eliminazione in corso: spariscono dalla libreria fra poco.",
        "empty.favorites" => "Ancora nessun preferito. Seleziona delle foto e scegli Preferito, oppure premi F su una foto aperta.",
        "empty.archive" => "L'archivio è vuoto. Le foto archiviate escono dalla timeline e restano nelle loro cartelle.",
        "folders.mine" => "Le mie foto",
        "folders.empty" => "In questa cartella non ci sono ancora foto.",
        "folders.gone" => "Questa cartella non c'è più, oppure non puoi vederla.",
        "live" => "Riproduci il movimento",
        "zoom" => "Ingrandisci",
        "menu.open" => "Apri",
        "menu.new_tab" => "Apri in una nuova scheda",
        "menu.select" => "Seleziona",
        "menu.deselect" => "Deseleziona",
        "menu.folder" => "Mostra nella cartella",
        "act.too_many" => "Troppe foto insieme: selezionane al massimo 10.000.",
        "act.too_many_download" => "Scarica al massimo 1.000 foto alla volta.",
        "act.delete_file" => "Eliminare questo file?",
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
        "act.selection" => "Выбор",
        "act.clear" => "Снять выбор",
        "act.selected" => "Выбрано: {n}",
        "act.select" => "Выбрать",
        "act.select_day" => "Выбрать день",
        "act.favorite" => "В избранное",
        "act.unfavorite" => "Убрать из избранного",
        "act.download" => "Скачать",
        "act.archive" => "В архив",
        "act.unarchive" => "Из архива",
        "act.delete" => "Удалить",
        "act.delete_forever" => "Удалить навсегда",
        "act.cancel" => "Отмена",
        "act.delete_files" => "Удалить файлы ({n})?",
        "act.to_recycle" => "Они попадут в корзину своей общей папки: их можно восстановить в «Файлах».",
        "act.no_recycle" => "У некоторых из этих общих папок нет корзины: эти файлы будут удалены навсегда.",
        "act.read_only" => "Некоторые из этих фото доступны только для просмотра: ничего не удалено.",
        "act.failed" => "Не получилось. Попробуйте ещё раз.",
        "act.archived" => "Перемещено в архив.",
        "act.unarchived" => "Возвращено в ленту.",
        "act.deleted" => "Удаление: скоро они исчезнут из библиотеки.",
        "empty.favorites" => "Пока нет избранного. Выберите фото и нажмите «В избранное» или клавишу F на открытом фото.",
        "empty.archive" => "Архив пуст. Фото в архиве не показываются в ленте и остаются в своих папках.",
        "folders.mine" => "Мои фото",
        "folders.empty" => "В этой папке пока нет фото.",
        "folders.gone" => "Этой папки больше нет, или у вас нет к ней доступа.",
        "live" => "Воспроизвести движение",
        "zoom" => "Масштаб",
        "menu.open" => "Открыть",
        "menu.new_tab" => "Открыть в новой вкладке",
        "menu.select" => "Выбрать",
        "menu.deselect" => "Снять выбор",
        "menu.folder" => "Показать в папке",
        "act.too_many" => "Слишком много фото сразу: выберите не более 10 000.",
        "act.too_many_download" => "Скачивайте не более 1 000 фото за раз.",
        "act.delete_file" => "Удалить этот файл?",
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
        "act.selection" => "选择",
        "act.clear" => "取消选择",
        "act.selected" => "已选择 {n} 项",
        "act.select" => "选择",
        "act.select_day" => "选择这一天",
        "act.favorite" => "收藏",
        "act.unfavorite" => "取消收藏",
        "act.download" => "下载",
        "act.archive" => "归档",
        "act.unarchive" => "取消归档",
        "act.delete" => "删除",
        "act.delete_forever" => "永久删除",
        "act.cancel" => "取消",
        "act.delete_files" => "删除 {n} 个文件？",
        "act.to_recycle" => "它们会进入所在共享文件夹的回收站，可在“文件”中恢复。",
        "act.no_recycle" => "其中部分共享文件夹没有回收站：这些文件将被永久删除。",
        "act.read_only" => "其中部分照片你只能查看：未删除任何内容。",
        "act.failed" => "操作失败，请重试。",
        "act.archived" => "已移至归档。",
        "act.unarchived" => "已移回时间线。",
        "act.deleted" => "正在删除，稍后会从图库中移除。",
        "empty.favorites" => "还没有收藏。选择照片后点“收藏”，或在打开的照片上按 F。",
        "empty.archive" => "归档为空。归档的照片不再显示在时间线中，并保留在原文件夹里。",
        "folders.mine" => "我的照片",
        "folders.empty" => "此文件夹中还没有照片。",
        "folders.gone" => "此文件夹已不存在，或你无权查看。",
        "live" => "播放动态",
        "zoom" => "缩放",
        "menu.open" => "打开",
        "menu.new_tab" => "在新标签页中打开",
        "menu.select" => "选择",
        "menu.deselect" => "取消选择",
        "menu.folder" => "在文件夹中显示",
        "act.too_many" => "一次选择的照片太多：最多选择 10,000 张。",
        "act.too_many_download" => "每次最多下载 1,000 张照片。",
        "act.delete_file" => "删除此文件？",
        _ => return None,
    })
}

/// The text of `key` with its `{n}` replaced by `n`.
pub fn tn(key: &str, n: usize) -> String {
    t(key).replace("{n}", &n.to_string())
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
            "act.selection", "act.clear", "act.selected", "act.select", "act.select_day", "act.favorite", "act.unfavorite", "act.download", "act.archive", "act.unarchive", "act.delete", "act.delete_forever", "act.cancel", "act.delete_files", "act.to_recycle", "act.no_recycle", "act.read_only", "act.failed", "act.archived", "act.unarchived", "act.deleted", "empty.favorites", "empty.archive", "folders.mine", "folders.empty", "folders.gone", "live", "zoom", "menu.open", "menu.new_tab", "menu.select", "menu.deselect", "menu.folder", "act.too_many", "act.too_many_download", "act.delete_file",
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
