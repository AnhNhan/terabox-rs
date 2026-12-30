//! The shared vocabulary: icons drawn as inline SVG, buttons, fields, bars, the modal shell
//! and the toast stack. Everything reads `App` from context — signals are not `PartialEq`
//! material for props, so no component takes the handle as one.

use dioxus_native::prelude::*;

use crate::opsx;
use crate::state::{App, ToastKind};

/// Stroke icons on a 24×24 grid, drawn as path data so one renderer path covers them all.
#[component]
pub fn Icon(name: &'static str, #[props(default = 18)] size: u32) -> Element {
    let paths: &[&str] = match name {
        "folder" => &["M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"],
        "link" => &[
            "M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71",
            "M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71",
        ],
        "transfers" => &["M7 16V4m0 0L3 8m4-4l4 4", "M17 8v12m0 0l4-4m-4 4l-4-4"],
        "user" => &[
            "M20 21v-2a4 4 0 0 0-4-4H8a4 4 0 0 0-4 4v2",
            "M12 3a4 4 0 1 0 0 8 4 4 0 0 0 0-8z",
        ],
        "upload" => &[
            "M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4",
            "M17 8l-5-5-5 5",
            "M12 3v12",
        ],
        "download" => &[
            "M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4",
            "M7 10l5 5 5-5",
            "M12 15V3",
        ],
        "trash" => &[
            "M3 6h18",
            "M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6",
            "M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2",
            "M10 11v6",
            "M14 11v6",
        ],
        "refresh" => &["M21 12a9 9 0 1 1-2.64-6.36", "M21 3v6h-6"],
        "rotate-ccw" => &["M1 4v6h6", "M3.51 15a9 9 0 1 0 2.13-9.36L1 10"],
        "sliders" => &[
            "M4 21v-7",
            "M4 10V3",
            "M12 21v-9",
            "M12 8V3",
            "M20 21v-5",
            "M20 12V3",
            "M1 14h6",
            "M9 8h6",
            "M17 16h6",
        ],
        "chevron-right" => &["M9 18l6-6-6-6"],
        "chevron-down" => &["M6 9l6 6 6-6"],
        "chevron-left" => &["M15 18l-6-6 6-6"],
        "x" => &["M18 6L6 18", "M6 6l12 12"],
        "check" => &["M20 6L9 17l-5-5"],
        "copy" => &[
            "M9 9h10a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H9a2 2 0 0 1-2-2V11a2 2 0 0 1 2-2z",
            "M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1",
        ],
        "file" => &[
            "M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z",
            "M14 2v6h6",
        ],
        "film" => &[
            "M3 4h18v16H3z",
            "M7 4v16",
            "M17 4v16",
            "M3 12h18",
            "M3 8h4",
            "M3 16h4",
            "M17 8h4",
            "M17 16h4",
        ],
        "archive" => &["M21 8v13H3V8", "M1 3h22v5H1z", "M10 12h4"],
        "alert" => &[
            "M10.29 3.86L1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z",
            "M12 9v4",
            "M12 17h.01",
        ],
        "info" => &[
            "M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18z",
            "M12 16v-4",
            "M12 8h.01",
        ],
        "clock" => &["M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18z", "M12 7v5l3 2"],
        "drive" => &[
            "M22 12H2",
            "M5.45 5.11L2 12v6a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-6l-3.45-6.89A2 2 0 0 0 16.76 4H7.24a2 2 0 0 0-1.79 1.11z",
            "M6 16h.01",
            "M10 16h.01",
        ],
        "lock" => &[
            "M5 11h14a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-7a2 2 0 0 1 2-2z",
            "M7 11V7a5 5 0 0 1 10 0v4",
        ],
        "key" => &[
            "M15.5 7.5a5.5 5.5 0 1 1-7.78 7.78 5.5 5.5 0 0 1 7.78-7.78z",
            "M15.5 7.5L19 4",
            "M21 2l-2 2",
            "M17.5 5.5L20 8",
        ],
        "logout" => &[
            "M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4",
            "M16 17l5-5-5-5",
            "M21 12H9",
        ],
        "switch" => &[
            "M17 1l4 4-4 4",
            "M3 11V9a4 4 0 0 1 4-4h14",
            "M7 23l-4-4 4-4",
            "M21 13v2a4 4 0 0 1-4 4H3",
        ],
        "image" => &[
            "M3 5h18v14H3z",
            "M8.5 11a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3z",
            "M21 15l-5-5L5 21",
        ],
        "plus" => &["M12 5v14", "M5 12h14"],
        "arrow-right" => &["M5 12h14", "M12 5l7 7-7 7"],
        "code" => &["M16 18l6-6-6-6", "M8 6l-6 6 6 6"],
        "inbox" => &[
            "M22 12h-6l-2 3h-4l-2-3H2",
            "M5.45 5.11L2 12v6a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-6l-3.45-6.89A2 2 0 0 0 16.76 4H7.24a2 2 0 0 0-1.79 1.11z",
        ],
        "open-folder" => &[
            "M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v1H3z",
            "M3 10h18l-2 8a2 2 0 0 1-2 1.5H5.5A2 2 0 0 1 3.5 18z",
        ],
        "hash" => &["M4 9h16", "M4 15h16", "M10 3L8 21", "M16 3l-2 18"],
        "eye" => &[
            "M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z",
            "M12 9a3 3 0 1 0 0 6 3 3 0 0 0 0-6z",
        ],
        "eye-off" => &[
            "M17.94 17.94A10.07 10.07 0 0 1 12 20c-7 0-11-8-11-8a18.45 18.45 0 0 1 5.06-5.94",
            "M9.9 4.24A9.12 9.12 0 0 1 12 4c7 0 11 8 11 8a18.5 18.5 0 0 1-2.16 3.19",
            "M14.12 14.12a3 3 0 1 1-4.24-4.24",
            "M1 1l22 22",
        ],
        "grid" => &[
            "M3 3h7v7H3z",
            "M14 3h7v7h-7z",
            "M14 14h7v7h-7z",
            "M3 14h7v7H3z",
        ],
        "list" => &[
            "M8 6h13",
            "M8 12h13",
            "M8 18h13",
            "M3 6h.01",
            "M3 12h.01",
            "M3 18h.01",
        ],
        _ => &["M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18z"],
    };
    rsx! {
        svg {
            width: "{size}",
            height: "{size}",
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "1.8",
            stroke_linecap: "round",
            stroke_linejoin: "round",
            for d in paths.iter() {
                path { d: "{d}" }
            }
        }
    }
}

/// The brand mark: a box with an open lid, up and down the two directions a transfer moves.
///
/// This is the same artwork as `assets/terabox-ui.svg`, which the launcher installs as the menu
/// icon; the two must change together. Drawn here as `rsx!` rather than loaded from the file
/// because the inline `<svg>` subtree is what the alpha renderer is known to rasterize: Blitz
/// serializes it back to SVG source for usvg, so the gradients below ride the same path the flat
/// mark did.
#[component]
pub fn BrandMark(#[props(default = 30)] size: u32) -> Element {
    rsx! {
        svg { width: "{size}", height: "{size}", view_box: "0 0 128 128", fill: "none",
            defs {
                linearGradient {
                    id: "terabox-plate",
                    x1: "12%",
                    y1: "6%",
                    x2: "88%",
                    y2: "94%",
                    stop { offset: "0%", stop_color: "#ffcc4d" }
                    stop { offset: "52%", stop_color: "#f7b32b" }
                    stop { offset: "100%", stop_color: "#c97d10" }
                }
                linearGradient {
                    id: "terabox-box",
                    x1: "0%",
                    y1: "0%",
                    x2: "100%",
                    y2: "100%",
                    stop { offset: "0%", stop_color: "#ffffff" }
                    stop { offset: "100%", stop_color: "#fff4db" }
                }
            }
            path {
                d: "M 64 8 C 22 8 8 22 8 64 C 8 106 22 120 64 120 C 106 120 120 106 120 64 C 120 22 106 8 64 8 Z",
                fill: "url(#terabox-plate)",
            }
            rect { x: "20", y: "25", width: "88", height: "15", rx: "7.5", fill: "#fff0cc" }
            rect { x: "24", y: "44", width: "80", height: "58", rx: "11", fill: "url(#terabox-box)" }
            rect { x: "38", y: "87", width: "52", height: "6", rx: "3", fill: "#c97d10", opacity: "0.28" }
            path {
                d: "M 46 80 L 46 53 M 36 62 L 46 51 L 56 62",
                stroke: "#b86d0b",
                stroke_width: "12.5",
                stroke_linecap: "round",
                stroke_linejoin: "round",
            }
            path {
                d: "M 46 80 L 46 53 M 36 62 L 46 51 L 56 62",
                stroke: "#ffffff",
                stroke_width: "7.5",
                stroke_linecap: "round",
                stroke_linejoin: "round",
            }
            path {
                d: "M 82 53 L 82 80 M 72 71 L 82 82 L 92 71",
                stroke: "#b86d0b",
                stroke_width: "12.5",
                stroke_linecap: "round",
                stroke_linejoin: "round",
            }
            path {
                d: "M 82 53 L 82 80 M 72 71 L 82 82 L 92 71",
                stroke: "#f7b32b",
                stroke_width: "7.5",
                stroke_linecap: "round",
                stroke_linejoin: "round",
            }
        }
    }
}

#[component]
pub fn Spinner(#[props(default = 16)] size: u32) -> Element {
    rsx! {
        span { class: "spinner",
            svg { width: "{size}", height: "{size}", view_box: "0 0 24 24", fill: "none",
                circle { cx: "12", cy: "12", r: "9", stroke: "currentColor", stroke_width: "2.5", opacity: "0.2" }
                path { d: "M21 12a9 9 0 0 0-9-9", stroke: "currentColor", stroke_width: "2.5", stroke_linecap: "round" }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BtnKind {
    Primary,
    Normal,
    Danger,
    Ghost,
}

#[component]
pub fn Btn(
    #[props(default = BtnKind::Normal)] kind: BtnKind,
    #[props(default)] icon: Option<&'static str>,
    #[props(default)] small: bool,
    #[props(default)] disabled: bool,
    #[props(default)] busy: bool,
    onclick: Callback<MouseEvent>,
    children: Element,
) -> Element {
    let kind_class = match kind {
        BtnKind::Primary => "btn-primary",
        BtnKind::Normal => "",
        BtnKind::Danger => "btn-danger",
        BtnKind::Ghost => "btn-ghost",
    };
    let disabled = disabled || busy;
    let icon_size = if small { 14 } else { 16 };
    rsx! {
        button {
            class: "btn {kind_class}",
            class: if small { "btn-sm" },
            disabled,
            onclick: move |evt| onclick.call(evt),
            if busy {
                Spinner { size: 14 }
            } else if let Some(icon) = icon {
                Icon { name: icon, size: icon_size }
            }
            {children}
        }
    }
}

#[component]
pub fn IconBtn(
    icon: &'static str,
    #[props(default)] danger: bool,
    #[props(default = 15)] size: u32,
    onclick: Callback<MouseEvent>,
    children: Element,
) -> Element {
    rsx! {
        button {
            class: "btn btn-icon btn-sm",
            class: if danger { "btn-danger" } else { "btn-ghost" },
            onclick: move |evt| onclick.call(evt),
            Icon { name: icon, size }
            {children}
        }
    }
}

/// The single-byte mask character used when `TextInput` hides a password.
///
/// `blitz-dom 0.3.0-beta.4` treats `type="password"` identically to `type="text"`, and
/// `parley::PlainEditor::set_text` preserves the cursor by clamping **UTF-8 byte offsets** to
/// the new buffer. Using a 1-byte ASCII mask character (`*`) keeps parley's byte-offset cursor
/// aligned after mid-field edits for all ASCII passwords, while copying from the masked input
/// puts only `*` on the clipboard.
pub const PASSWORD_MASK_CHAR: char = '*';

/// Reconcile an `oninput` edit emitted from a masked display buffer back onto the real `secret`.
///
/// The rendered `<input>` holds `PASSWORD_MASK_CHAR` repeated `secret.chars().count()` times.
/// Any contiguous span of `mask_char` at the start or end of `new_display` (bounded by the
/// original length of `secret`) represents untouched prefix/suffix characters of `secret`; any
/// middle characters in `new_display` are newly inserted text replacing the middle slice of
/// `secret`.
pub fn apply_masked_edit(secret: &str, new_display: &str, mask_char: char) -> String {
    let secret_chars: Vec<char> = secret.chars().collect();
    let display_chars: Vec<char> = new_display.chars().collect();
    let old_len = secret_chars.len();
    let new_len = display_chars.len();

    let mut prefix = 0;
    while prefix < old_len && prefix < new_len && display_chars[prefix] == mask_char {
        prefix += 1;
    }

    let mut suffix = 0;
    while suffix < (old_len - prefix)
        && suffix < (new_len - prefix)
        && display_chars[new_len - 1 - suffix] == mask_char
    {
        suffix += 1;
    }

    let mut out = String::with_capacity(secret.len().max(new_display.len()));
    for &c in &secret_chars[..prefix] {
        out.push(c);
    }
    for &c in &display_chars[prefix..new_len - suffix] {
        out.push(c);
    }
    for &c in &secret_chars[old_len - suffix..] {
        out.push(c);
    }
    out
}

/// Mask `secret` for display in an unrevealed password field.
pub fn mask_password(secret: &str, mask_char: char) -> String {
    std::iter::repeat_n(mask_char, secret.chars().count()).collect()
}

/// A controlled text field. Focus is a signal-driven class because the renderer does not
/// style `:focus`; Enter is offered to forms as a callback.
///
/// When `password` is true, the value is masked at the app layer (since `blitz-dom 0.3.0-beta.4`
/// does not mask `type="password"`) and paired with an inline reveal toggle button.
#[component]
pub fn TextInput(
    value: Signal<String>,
    #[props(default)] password: bool,
    #[props(default)] mono: bool,
    #[props(default)] big: bool,
    #[props(default)] placeholder: &'static str,
    #[props(default)] onenter: Option<Callback<()>>,
) -> Element {
    let mut value = value;
    let mut focused = use_signal(|| false);
    let mut revealed = use_signal(|| false);

    let is_masked = password && !revealed();
    let display_value = if is_masked {
        mask_password(&value.read(), PASSWORD_MASK_CHAR)
    } else {
        value.read().clone()
    };

    let input_el = rsx! {
        input {
            class: "input",
            class: if mono { "mono" },
            class: if big { "big" },
            class: if password { "has-toggle" },
            class: if focused() { "focused" },
            r#type: if is_masked { "password" } else { "text" },
            value: "{display_value}",
            placeholder,
            onfocus: move |_| focused.set(true),
            onfocusout: move |_| focused.set(false),
            oninput: move |evt: FormEvent| {
                let raw = evt.value();
                if password && !*revealed.peek() {
                    let cur = value.peek().clone();
                    let next = apply_masked_edit(&cur, &raw, PASSWORD_MASK_CHAR);
                    value.set(next);
                } else {
                    value.set(raw);
                }
            },
            onkeydown: move |evt| {
                if matches!(evt.key(), Key::Named(NamedKey::Enter))
                    && let Some(cb) = onenter
                {
                    cb.call(());
                }
            },
        }
    };

    // Blitz does not paint the `placeholder` attribute, so an empty field gets a hint drawn
    // as an overlay that ignores the pointer and disappears on the first keystroke.
    let show_hint = !placeholder.is_empty() && value.read().is_empty();
    let hint_big = big;

    if password {
        let eye_icon = if revealed() { "eye-off" } else { "eye" };
        rsx! {
            div { class: "input-password-wrap",
                {input_el}
                if show_hint {
                    span { class: "input-hint", class: if hint_big { "big" }, "{placeholder}" }
                }
                button {
                    class: "input-reveal-btn",
                    r#type: "button",
                    onclick: move |evt: MouseEvent| {
                        evt.stop_propagation();
                        revealed.set(!revealed());
                    },
                    Icon { name: eye_icon, size: 15 }
                }
            }
        }
    } else {
        rsx! {
            div { class: "input-password-wrap",
                {input_el}
                if show_hint {
                    span { class: "input-hint", class: if hint_big { "big" }, "{placeholder}" }
                }
            }
        }
    }
}

#[component]
pub fn Check(checked: Signal<bool>, label: String) -> Element {
    let mut checked = checked;
    rsx! {
        label {
            class: "check-row",
            onclick: move |_| checked.set(!checked()),
            CheckBox {
                checked: checked(),
                ontoggle: Callback::new(move |v| checked.set(v)),
            }
            "{label}"
        }
    }
}

/// A checkbox drawn by the app, not the renderer: the native one is a white box on this
/// dark theme, and its zero-width border stroke is what the renderer warns about.
#[component]
pub fn CheckBox(checked: bool, ontoggle: Callback<bool>) -> Element {
    rsx! {
        button {
            class: "checkbox",
            class: if checked { "on" },
            onclick: move |evt| {
                evt.stop_propagation();
                ontoggle.call(!checked);
            },
            if checked {
                Icon { name: "check", size: 11 }
            }
        }
    }
}

/// A progress bar. `state` is "", "done" or "failed".
#[component]
pub fn Bar(
    frac: f64,
    #[props(default)] state: &'static str,
    #[props(default)] thin: bool,
) -> Element {
    let pct = (frac * 100.0).clamp(0.0, 100.0);
    rsx! {
        div { class: "progress", class: if thin { "thin" },
            div { class: "progress-fill {state}", style: "width: {pct:.2}%" }
        }
    }
}

#[component]
pub fn Empty(
    #[props(default = "inbox")] icon: &'static str,
    title: String,
    sub: String,
    children: Element,
) -> Element {
    rsx! {
        div { class: "empty",
            div { class: "empty-icon", Icon { name: icon, size: 28 } }
            div { class: "empty-title", "{title}" }
            div { class: "empty-sub", "{sub}" }
            {children}
        }
    }
}

#[component]
pub fn SkeletonRows(#[props(default = 8)] n: usize) -> Element {
    rsx! {
        for i in 0..n {
            div { class: "skel-row", key: "{i}",
                div { class: "skel", style: "width: 30px; height: 30px; border-radius: 8px" }
                div { class: "skel", style: "height: 12px; flex: 1; max-width: {220 + (i * 53) % 260}px" }
                div { class: "skel", style: "width: 64px; height: 12px" }
                div { class: "skel", style: "width: 110px; height: 12px" }
            }
        }
    }
}

#[component]
pub fn CopyBtn(text: String, #[props(default)] small: bool) -> Element {
    let mut copied = use_signal(|| false);
    let text2 = text.clone();
    rsx! {
        Btn {
            small,
            icon: if copied() { Some("check") } else { Some("copy") },
            onclick: move |_| {
                if opsx::copy(&text2) {
                    copied.set(true);
                    spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
                        copied.set(false);
                    });
                }
            },
            if copied() { "Copied" } else { "Copy" }
        }
    }
}

/// The shell every modal wears: overlay click and Escape close it, the panel keeps its own
/// clicks. `footer` carries the action buttons.
#[component]
pub fn ModalShell(
    title: String,
    #[props(default)] wide: bool,
    #[props(default)] expanded: bool,
    onclose: Callback<()>,
    children: Element,
    footer: Element,
) -> Element {
    rsx! {
        div { class: "overlay", onclick: move |_| onclose.call(()),
            div {
                class: "modal",
                class: if wide { "wide" },
                class: if expanded { "expanded" },
                onclick: move |evt| evt.stop_propagation(),
                div { class: "modal-head",
                    div { class: "modal-title", "{title}" }
                    button { class: "modal-x", onclick: move |_| onclose.call(()),
                        Icon { name: "x", size: 16 }
                    }
                }
                div { class: "modal-body", {children} }
                div { class: "modal-foot", {footer} }
            }
        }
    }
}

/// Split a Drive path input into `(parent_dir, name_prefix)` for directory autocomplete.
/// Preserves whether the user ended with `/` so `"/Media/"` completes inside `"/Media"`.
pub fn split_drive_input(input: &str) -> (String, String) {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return ("/".to_string(), String::new());
    }
    let trailing_slash = trimmed.ends_with('/');
    let mut parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return ("/".to_string(), String::new());
    }
    if trailing_slash {
        return (format!("/{}", parts.join("/")), String::new());
    }
    let prefix = parts.pop().unwrap_or_default().to_string();
    let parent = if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    };
    (parent, prefix)
}

/// Suggest Drive folder paths matching `input`, prioritizing direct children of the current parent
/// directory (basename prefix then substring), then other cached folders matching the path.
pub fn match_drive_folders(
    input: &str,
    parent_children: &[String],
    known_folders: &[String],
) -> Vec<String> {
    let (parent, prefix) = split_drive_input(input);
    let prefix_low = prefix.to_ascii_lowercase();
    let norm_query = if prefix.is_empty() {
        if parent == "/" {
            "/".to_string()
        } else {
            format!("{parent}/")
        }
    } else if parent == "/" {
        format!("/{prefix}")
    } else {
        format!("{parent}/{prefix}")
    }
    .to_ascii_lowercase();

    let mut out: Vec<String> = Vec::new();
    let mut push = |p: &str| {
        if out.len() < 8 && !out.iter().any(|existing| existing == p) {
            out.push(p.to_string());
        }
    };

    // 1. Direct children of `parent`: basename prefix match first, then substring match.
    for child in parent_children {
        let base = child.rsplit('/').next().unwrap_or(child);
        if prefix_low.is_empty() || base.to_ascii_lowercase().starts_with(&prefix_low) {
            push(child);
        }
    }
    if !prefix_low.is_empty() {
        for child in parent_children {
            let base = child.rsplit('/').next().unwrap_or(child);
            let low = base.to_ascii_lowercase();
            if !low.starts_with(&prefix_low) && low.contains(&prefix_low) {
                push(child);
            }
        }
    }

    // 2. Previously visited folders from the local encrypted cache: prefix match then substring.
    for folder in known_folders {
        if folder == "/" && norm_query != "/" {
            continue;
        }
        if folder.to_ascii_lowercase().starts_with(&norm_query) {
            push(folder);
        }
    }
    if norm_query != "/" {
        for folder in known_folders {
            if folder == "/" {
                continue;
            }
            let low = folder.to_ascii_lowercase();
            if !low.starts_with(&norm_query) && low.contains(&norm_query) {
                push(folder);
            }
        }
    }
    out
}

/// Controlled Drive folder input with instant cache + live parent-directory folder autocomplete.
/// `Tab` completes the highlighted folder (or drills into it with `/` if already exact), `↑`/`↓`
/// move the highlight, and clicking any row selects that folder.
#[component]
pub fn DrivePathInput(
    value: Signal<String>,
    #[props(default = "/")] placeholder: &'static str,
) -> Element {
    let app = use_context::<App>();
    let mut value = value;
    let mut focused = use_signal(|| false);
    let mut active_idx = use_signal(|| 0usize);
    let mut last_val = use_signal(|| value.peek().clone());
    let mut fetched_parents = use_signal(std::collections::HashMap::<String, Vec<String>>::new);
    let mut loading_parent = use_signal(|| None::<String>);

    let ops_eff = app.ops;
    use_effect(move || {
        let current = value();
        if *last_val.peek() != current {
            last_val.set(current.clone());
            active_idx.set(0);
        }
        let Some(ops) = ops_eff.read().clone() else {
            return;
        };
        let (parent, _) = split_drive_input(&current);
        if fetched_parents.peek().contains_key(&parent)
            || loading_parent.peek().as_deref() == Some(parent.as_str())
        {
            return;
        }
        if let Ok(Some(served)) = ops.cached_listing(None, &parent) {
            let is_fresh = served.fresh();
            let dirs: Vec<String> = served
                .entries
                .into_iter()
                .filter(|e| e.is_dir)
                .map(|e| e.path)
                .collect();
            fetched_parents.write().insert(parent.clone(), dirs);
            if is_fresh {
                return;
            }
        }
        loading_parent.set(Some(parent.clone()));
        spawn(async move {
            if let Ok(entries) = ops.list(None, &parent, 1000).await {
                let dirs: Vec<String> = entries
                    .into_iter()
                    .filter(|e| e.is_dir)
                    .map(|e| e.path)
                    .collect();
                fetched_parents.write().insert(parent.clone(), dirs);
            } else {
                fetched_parents.write().entry(parent.clone()).or_default();
            }
            if loading_parent.peek().as_deref() == Some(parent.as_str()) {
                loading_parent.set(None);
            }
        });
    });

    let current = value.read().clone();
    let (parent, _) = split_drive_input(&current);
    let parent_children = fetched_parents
        .read()
        .get(&parent)
        .cloned()
        .unwrap_or_default();
    let known = app
        .ops()
        .map(|o| o.cached_folders(None))
        .unwrap_or_else(|| vec!["/".to_string()]);
    let suggestions = match_drive_folders(&current, &parent_children, &known);
    let hi = if suggestions.is_empty() {
        0
    } else {
        active_idx().min(suggestions.len() - 1)
    };
    let is_loading = loading_parent.read().as_deref() == Some(parent.as_str());
    let show_menu = focused() && (!suggestions.is_empty() || is_loading);

    let sugg_keys = suggestions.clone();
    rsx! {
        div { class: "ac-wrap",
            input {
                class: "input mono",
                class: if focused() { "focused" },
                r#type: "text",
                value: "{current}",
                placeholder,
                onfocus: move |_| focused.set(true),
                onfocusout: move |_| focused.set(false),
                oninput: move |evt| {
                    value.set(evt.value());
                    focused.set(true);
                },
                onkeydown: move |evt| {
                    match evt.key() {
                        Key::Named(NamedKey::ArrowDown) => {
                            if !sugg_keys.is_empty() {
                                evt.prevent_default();
                                active_idx.set((hi + 1) % sugg_keys.len());
                            }
                        }
                        Key::Named(NamedKey::ArrowUp) => {
                            if !sugg_keys.is_empty() {
                                evt.prevent_default();
                                active_idx.set(if hi == 0 { sugg_keys.len() - 1 } else { hi - 1 });
                            }
                        }
                        Key::Named(NamedKey::Tab) => {
                            if let Some(chosen) = sugg_keys.get(hi) {
                                evt.prevent_default();
                                let cur = value.peek().trim().to_string();
                                if &cur == chosen && chosen != "/" {
                                    value.set(format!("{chosen}/"));
                                } else {
                                    value.set(chosen.clone());
                                }
                            }
                        }
                        Key::Named(NamedKey::Escape) if focused() => {
                            evt.stop_propagation();
                            focused.set(false);
                        }
                        _ => {}
                    }
                },
            }
            if show_menu {
                div { class: "ac-list",
                    for (i, item) in suggestions.iter().enumerate() {
                        {
                            let cls = if i == hi { "ac-item active" } else { "ac-item" };
                            let chosen = item.clone();
                            rsx! {
                                button {
                                    key: "{item}",
                                    class: "{cls}",
                                    r#type: "button",
                                    onmousedown: move |evt| {
                                        evt.prevent_default();
                                        evt.stop_propagation();
                                        let cur = value.peek().trim().to_string();
                                        let next = if cur == chosen && chosen != "/" {
                                            format!("{chosen}/")
                                        } else {
                                            chosen.clone()
                                        };
                                        value.set(next);
                                        focused.set(true);
                                    },
                                    Icon { name: "folder", size: 13 }
                                    span { "{item}" }
                                }
                            }
                        }
                    }
                    if is_loading {
                        div { class: "ac-sub", "loading {parent}…" }
                    }
                }
            }
        }
    }
}

/// The toast stack: results and failures, each with the taxonomy's hint and, when the next
/// step is a view away, a button that goes there.
#[component]
pub fn Toasts() -> Element {
    let app = use_context::<App>();
    let toasts = app.toasts.read().clone();
    rsx! {
        div { class: "toasts",
            for toast in toasts {
                {
                    let kind_class = match toast.kind {
                        ToastKind::Success => "success",
                        ToastKind::Error => "error",
                        ToastKind::Info => "info",
                    };
                    let icon = match toast.kind {
                        ToastKind::Success => "check",
                        ToastKind::Error => "alert",
                        ToastKind::Info => "info",
                    };
                    let mut app_action = app.clone();
                    let mut app_close = app.clone();
                    let id = toast.id;
                    rsx! {
                        div { key: "{toast.id}", class: "toast {kind_class}",
                            span { class: "toast-icon", Icon { name: icon, size: 16 } }
                            div { class: "toast-body",
                                div { class: "toast-title", "{toast.title}" }
                                if let Some(text) = &toast.text {
                                    div { class: "toast-text", "{text}" }
                                }
                                if let Some((label, view)) = toast.action {
                                    div { class: "toast-action",
                                        Btn {
                                            small: true,
                                            onclick: move |_| {
                                                app_action.view.set(view);
                                                app_action.toasts.write().retain(|t| t.id != id);
                                            },
                                            "{label}"
                                        }
                                    }
                                }
                            }
                            button {
                                class: "toast-close",
                                onclick: move |_| app_close.toasts.write().retain(|t| t.id != id),
                                Icon { name: "x", size: 13 }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PASSWORD_MASK_CHAR, apply_masked_edit, mask_password, match_drive_folders,
        split_drive_input,
    };

    #[test]
    fn mask_password_repeats_mask_char_per_unicode_scalar() {
        assert_eq!(mask_password("", PASSWORD_MASK_CHAR), "");
        assert_eq!(mask_password("hunter2", PASSWORD_MASK_CHAR), "*******");
        assert_eq!(mask_password("päss🔑", PASSWORD_MASK_CHAR), "*****");
    }

    #[test]
    fn apply_masked_edit_handles_typing_insertion_deletion_and_paste() {
        let m = PASSWORD_MASK_CHAR;
        // Typing characters one by one from empty.
        let s = apply_masked_edit("", "h", m);
        assert_eq!(s, "h");
        let s = apply_masked_edit(&s, "*u", m);
        assert_eq!(s, "hu");
        let s = apply_masked_edit(&s, "**n", m);
        assert_eq!(s, "hun");

        // Inserting in the middle ("hun" -> "hXun").
        let s = apply_masked_edit(&s, "*X**", m);
        assert_eq!(s, "hXun");

        // Prepending at the start ("hXun" -> "ZhXun").
        let s = apply_masked_edit(&s, "Z****", m);
        assert_eq!(s, "ZhXun");

        // Backspace at the end ("ZhXun" -> "ZhXu").
        let s = apply_masked_edit(&s, "****", m);
        assert_eq!(s, "ZhXu");

        // Deleting 2 chars from the end ("ZhXu" -> "Zh").
        let s = apply_masked_edit(&s, "**", m);
        assert_eq!(s, "Zh");

        // Replacing in the middle ("Zh" -> "ZXYh").
        let s = apply_masked_edit(&s, "*XY*", m);
        assert_eq!(s, "ZXYh");

        // Select-all + paste replacement ("ZXYh" -> "hunter2").
        let s = apply_masked_edit(&s, "hunter2", m);
        assert_eq!(s, "hunter2");

        // Multi-byte unicode characters preserved across edits.
        let s = apply_masked_edit("päss", "****🔑", m);
        assert_eq!(s, "päss🔑");
        let s = apply_masked_edit(&s, "****", m);
        assert_eq!(s, "päss");

        // Literal mask character typed at the end appends `mask_char`.
        let s = apply_masked_edit("abc", "****", m);
        assert_eq!(s, "abc*");

        // Select-all + delete clears the secret.
        let s = apply_masked_edit(&s, "", m);
        assert_eq!(s, "");
    }

    #[test]
    fn split_drive_input_separates_parent_and_prefix() {
        assert_eq!(split_drive_input(""), ("/".to_string(), String::new()));
        assert_eq!(split_drive_input("/"), ("/".to_string(), String::new()));
        assert_eq!(
            split_drive_input("/Me"),
            ("/".to_string(), "Me".to_string())
        );
        assert_eq!(split_drive_input("Me"), ("/".to_string(), "Me".to_string()));
        assert_eq!(
            split_drive_input("/Media/"),
            ("/Media".to_string(), String::new())
        );
        assert_eq!(
            split_drive_input("/Media//Ph"),
            ("/Media".to_string(), "Ph".to_string())
        );
    }

    #[test]
    fn match_drive_folders_prioritizes_direct_children_before_known_cache() {
        let children = vec![
            "/Media/Photos".to_string(),
            "/Media/Videos".to_string(),
            "/Media/RawPhotos".to_string(),
        ];
        let known = vec![
            "/".to_string(),
            "/Media".to_string(),
            "/Media/Photos".to_string(),
            "/Media/Archive/PhotoBackup".to_string(),
        ];
        assert_eq!(
            match_drive_folders("/Media/Ph", &children, &known),
            vec!["/Media/Photos".to_string(), "/Media/RawPhotos".to_string(),]
        );
        assert_eq!(
            match_drive_folders("/Media/", &children, &known),
            vec![
                "/Media/Photos".to_string(),
                "/Media/Videos".to_string(),
                "/Media/RawPhotos".to_string(),
                "/Media/Archive/PhotoBackup".to_string(),
            ]
        );
    }
}
