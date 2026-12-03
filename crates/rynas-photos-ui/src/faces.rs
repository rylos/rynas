//! The faces of the photo in the viewer (M5, `GET asset/{id}/faces`): while the info panel is
//! open, a box over each face (its name below it) and, in the panel, a row per face: its
//! picture, the user's name for the person (typed there, as on the People page), and what to do
//! when the NAS got it wrong: move it to a named person, start a new person with it, or "not
//! this person" (it then belongs to nobody, and the NAS leaves it there). Pointing at a row
//! lights its box, and the other way round.

use leptos::prelude::*;
use rynas_api_types::photos::{AssetFaces, FaceEntry, FaceMove, FaceMoved, People, PersonPatch};

use crate::api;
use crate::i18n::t;

pub type Faces = LocalResource<Option<AssetFaces>>;

/// The faces of the photo shown, asked only while `on` (the panel open).
pub fn load(current: RwSignal<Option<i64>>, on: Signal<bool>) -> Faces {
    LocalResource::new(move || {
        let (id, on) = (current.get(), on.get());
        async move {
            match (id, on) {
                (Some(id), true) => api::get::<AssetFaces>(&format!("/asset/{id}/faces")).await.ok(),
                _ => None,
            }
        }
    })
}

/// The boxes over the photo: placed on the picture as drawn (`img`, inside the `stage`),
/// left out while zoomed.
#[component]
pub fn FaceBoxes(
    faces: Faces,
    img: NodeRef<leptos::html::Img>,
    stage: NodeRef<leptos::html::Div>,
    lit: RwSignal<Option<i64>>,
    /// Shown: the panel open, the picture loaded, not zoomed.
    show: Signal<bool>,
) -> impl IntoView {
    // the window's size changing moves the picture
    let tick = RwSignal::new(0u32);
    let handle = window_event_listener(leptos::ev::resize, move |_| tick.update(|n| *n = n.wrapping_add(1)));
    on_cleanup(move || handle.remove());
    // and so do the panel opening and the zoom easing back: measured again once settled
    Effect::new(move || {
        if show.get() {
            leptos::task::spawn_local(async move {
                api::sleep_ms(320).await;
                let _ = tick.try_update(|n| *n = n.wrapping_add(1));
            });
        }
    });
    let frame = move || {
        tick.track();
        let (i, s) = (img.get()?, stage.get()?);
        let (r, sr) = (i.get_bounding_client_rect(), s.get_bounding_client_rect());
        (r.width() > 0.0).then(|| (r.left() - sr.left(), r.top() - sr.top(), r.width(), r.height()))
    };
    move || {
        if !show.get() {
            return None;
        }
        let list = faces.get().flatten()?.faces;
        let (fx, fy, fw, fh) = frame()?;
        Some(view! {
            <div class="ph-face-boxes" aria-hidden="true">
                {list.into_iter().map(|f| {
                    let id = f.id;
                    let style = format!("left:{:.1}px;top:{:.1}px;width:{:.1}px;height:{:.1}px", fx + f.x * fw, fy + f.y * fh, f.w * fw, f.h * fh);
                    view! {
                        <div class="ph-face-box" class:lit=move || lit.get() == Some(id) style=style
                            on:pointerenter=move |_| lit.set(Some(id)) on:pointerleave=move |_| lit.set(None)>
                            {(!f.name.is_empty()).then(|| view! { <span class="ph-face-label">{f.name.clone()}</span> })}
                        </div>
                    }
                }).collect_view()}
            </div>
        })
    }
}

/// The faces' rows in the info panel.
#[component]
pub fn FacesPanel(faces: Faces, lit: RwSignal<Option<i64>>) -> impl IntoView {
    // the named people, the places a face can be moved to (asked once the panel shows faces)
    let people = LocalResource::new(move || async move { api::get::<People>("/people").await.ok() });
    move || {
        let list = faces.get().flatten()?.faces;
        if list.is_empty() {
            return None;
        }
        Some(view! {
            <section class="ph-faces">
                <h3 class="ph-faces-title">{t("nav.people")}</h3>
                <ul class="ph-faces-list">
                    {list.into_iter().map(|f| row(f, faces, people, lit)).collect_view()}
                </ul>
            </section>
        })
    }
}

fn row(f: FaceEntry, faces: Faces, people: LocalResource<Option<People>>, lit: RwSignal<Option<i64>>) -> impl IntoView {
    let id = f.id;
    let person = f.person;
    let name = RwSignal::new(f.name.clone());
    let busy = RwSignal::new(false);
    let save = move || {
        let Some(p) = person else { return };
        let n = name.get_untracked();
        leptos::task::spawn_local(async move {
            let _ = api::patch::<_, serde_json::Value>(&format!("/person/{p}"), &PersonPatch { name: Some(n), hidden: None }).await;
            faces.refetch();
            people.refetch();
        });
    };
    let apply = move |v: String| {
        let m = match v.as_str() {
            "new" => FaceMove { person: None, new_person: true },
            "none" => FaceMove { person: None, new_person: false },
            n => match n.parse::<i64>() {
                Ok(p) => FaceMove { person: Some(p), new_person: false },
                Err(_) => return,
            },
        };
        busy.set(true);
        leptos::task::spawn_local(async move {
            let _ = api::patch::<_, FaceMoved>(&format!("/face/{id}"), &m).await;
            busy.set(false);
            faces.refetch();
            people.refetch();
        });
    };
    let src = format!("{}/face/{id}/thumb", api::base());
    view! {
        <li class="ph-face-row" class:lit=move || lit.get() == Some(id) on:pointerenter=move |_| lit.set(Some(id)) on:pointerleave=move |_| lit.set(None)>
            <img class="ph-face-pic" src=src alt="" loading="lazy" decoding="async" draggable="false" />
            <div class="ph-face-main">
                {match person {
                    Some(_) => view! {
                        <input class="ph-input ph-face-name" type="text" maxlength="100" placeholder=move || t("faces.add_name") aria-label=move || t("faces.name")
                            prop:value=move || name.get()
                            on:input=move |ev| name.set(event_target_value(&ev))
                            on:change=move |_| save()
                            on:focus=move |_| lit.set(Some(id))
                            on:keydown=move |ev: leptos::ev::KeyboardEvent| if ev.key() == "Enter" { save(); } />
                    }.into_any(),
                    None => view! { <span class="ph-face-nobody">{t("faces.nobody")}</span> }.into_any(),
                }}
                <select class="ph-input ph-face-move" aria-label=move || t("faces.move") disabled=move || busy.get()
                    on:change=move |ev| { let v = event_target_value(&ev); apply(v); }>
                    <option value="" selected>{t("faces.move")}</option>
                    {move || people.get().flatten().map(|p| {
                        p.people.into_iter().filter(|q| !q.name.is_empty() && Some(q.id) != person).map(|q| {
                            view! { <option value=q.id.to_string()>{q.name}</option> }
                        }).collect_view()
                    })}
                    <option value="new">{t("faces.new_person")}</option>
                    {person.is_some().then(|| view! { <option value="none">{t("faces.not_this")}</option> })}
                </select>
            </div>
        </li>
    }
}
