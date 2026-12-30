//! Settings: persistent UI and transfer defaults stored in `ui.toml`.

use dioxus_native::prelude::*;

use crate::fmt;
use crate::opsx;
use crate::prefs;
use crate::state::{App, ToastKind};
use crate::ui::{Btn, BtnKind, CheckBox, TextInput};

#[component]
pub fn SettingsView() -> Element {
    let app = use_context::<App>();
    let hidpi = crate::window_scale_factor();
    let cur_prefs = app.prefs.read().clone();
    let scale = *app.scale.read();
    let cache_enabled = *app.cache_enabled.read();
    let tier_conc = app.tier_concurrency();
    let effective_conc = app.default_concurrency();
    let effective_spans = app.default_spans();
    let effective_dir = opsx::default_download_dir_for(&app).display().to_string();

    let init_dir = cur_prefs.download_dir.clone().unwrap_or_default();
    let mut dir_draft = use_signal(move || init_dir);
    let mut preview_cache_bytes = use_signal(crate::modals::preview_cache_usage);
    let pcache_bytes = preview_cache_bytes();
    let pcache_label = format!(
        "{} / {}",
        fmt::bytes(pcache_bytes),
        fmt::bytes(crate::modals::PREVIEW_CACHE_MAX_BYTES)
    );
    let pcache_empty = pcache_bytes == 0;
    let prefs_file = prefs::path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "ui.toml".to_string());

    let conc_label = match cur_prefs.concurrency {
        Some(n) => format!("{n} file(s)"),
        None => format!("Auto ({tier_conc})"),
    };
    let spans_label = match cur_prefs.spans {
        Some(n) => format!("{n}"),
        None => format!("Auto ({})", terabox_core::ops::DEFAULT_SPANS),
    };
    let conc_is_auto = cur_prefs.concurrency.is_none();
    let spans_is_auto = cur_prefs.spans.is_none();
    let dir_is_default = cur_prefs.download_dir.is_none();
    let scale_is_default = cur_prefs.scale.is_none();

    let app_dir_save = app.clone();
    let app_dir_browse = app.clone();
    let app_dir_reset = app.clone();
    let app_conc_dec = app.clone();
    let app_conc_inc = app.clone();
    let app_conc_auto = app.clone();
    let app_spans_dec = app.clone();
    let app_spans_inc = app.clone();
    let app_spans_auto = app.clone();
    let app_scale_dec = app.clone();
    let app_scale_inc = app.clone();
    let app_scale_reset = app.clone();
    let app_cache = app.clone();
    let app_thumbs = app.clone();
    let app_wire_dump = app.clone();
    let app_handover = app.clone();
    let app_repo_open = app.clone();
    let app_repo_copy = app.clone();
    let wire_dump_enabled = cur_prefs.wire_dump;
    let invoker_handover_enabled = cur_prefs.invoker_handover;
    let wire_dump_file = prefs::default_wire_dump_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "wire-dump.jsonl".to_string());

    rsx! {
        div { class: "view-head",
            div {
                div { class: "view-title", "Settings" }
                div { class: "view-sub", "Transfer defaults, appearance, and local cache · {prefs_file}" }
            }
        }
        div { class: "view-body",
            div { class: "section-title", "Transfers" span { class: "section-rule" } }
            div { class: "card settings-card",
                div { class: "setting-row stack",
                    div { class: "setting-info",
                        div { class: "setting-label", "Default download location" }
                        div { class: "setting-desc",
                            "Where new downloads save by default. Currently: {effective_dir}"
                        }
                    }
                    div { class: "setting-path-row",
                        TextInput {
                            value: dir_draft,
                            placeholder: "System default download folder",
                            mono: true,
                        }
                        Btn {
                            small: true,
                            icon: Some("folder"),
                            onclick: move |_| {
                                let app = app_dir_browse.clone();
                                spawn(async move {
                                    if let Some(p) = opsx::pick_folder().await {
                                        let s = p.display().to_string();
                                        dir_draft.set(s.clone());
                                        app.set_download_dir(Some(s));
                                    }
                                });
                            },
                            "Browse…"
                        }
                        Btn {
                            small: true,
                            kind: BtnKind::Primary,
                            onclick: move |_| {
                                let v = dir_draft.peek().clone();
                                app_dir_save.set_download_dir(Some(v));
                                app_dir_save.ok("Saved", "Default download location updated");
                            },
                            "Save"
                        }
                        Btn {
                            small: true,
                            kind: BtnKind::Ghost,
                            disabled: dir_is_default,
                            onclick: move |_| {
                                dir_draft.set(String::new());
                                app_dir_reset.set_download_dir(None);
                            },
                            "Reset"
                        }
                    }
                }
                div { class: "setting-row",
                    div { class: "setting-info",
                        div { class: "setting-label", "Parallel file concurrency" }
                        div { class: "setting-desc",
                            "Shared transfer slot budget for downloads and uploads (Auto: 4 free / 24 premium)."
                        }
                    }
                    div { class: "setting-ctrl",
                        div { class: "scale-ctl",
                            button {
                                class: "scale-btn",
                                onclick: move |_| {
                                    app_conc_dec.set_concurrency(Some(effective_conc.saturating_sub(1).max(1)));
                                },
                                "−"
                            }
                            span { class: "setting-val", "{conc_label}" }
                            button {
                                class: "scale-btn",
                                onclick: move |_| {
                                    app_conc_inc.set_concurrency(Some((effective_conc + 1).min(64)));
                                },
                                "+"
                            }
                        }
                        Btn {
                            small: true,
                            kind: BtnKind::Ghost,
                            disabled: conc_is_auto,
                            onclick: move |_| app_conc_auto.set_concurrency(None),
                            "Auto"
                        }
                    }
                }
                div { class: "setting-row",
                    div { class: "setting-info",
                        div { class: "setting-label", "Byte spans per large file" }
                        div { class: "setting-desc",
                            "Parallel byte-range streams per large file download."
                        }
                    }
                    div { class: "setting-ctrl",
                        div { class: "scale-ctl",
                            button {
                                class: "scale-btn",
                                onclick: move |_| {
                                    app_spans_dec.set_spans(Some(effective_spans.saturating_sub(1).max(1)));
                                },
                                "−"
                            }
                            span { class: "setting-val", "{spans_label}" }
                            button {
                                class: "scale-btn",
                                onclick: move |_| {
                                    app_spans_inc.set_spans(Some((effective_spans + 1).min(16)));
                                },
                                "+"
                            }
                        }
                        Btn {
                            small: true,
                            kind: BtnKind::Ghost,
                            disabled: spans_is_auto,
                            onclick: move |_| app_spans_auto.set_spans(None),
                            "Auto"
                        }
                    }
                }
                div { class: "setting-row",
                    div { class: "setting-info",
                        div { class: "setting-label", "Hand over browser share downloads" }
                        div { class: "setting-desc",
                            "When a terabox://transfer/ link matches another profile, redeem the ticket there and hand shared folder downloads to the active account (e.g. for premium speed)."
                        }
                    }
                    div { class: "setting-ctrl",
                        label { class: "check-row",
                            CheckBox {
                                checked: invoker_handover_enabled,
                                ontoggle: Callback::new(move |v| app_handover.set_invoker_handover(v)),
                            }
                            if invoker_handover_enabled { "Enabled" } else { "Disabled" }
                        }
                    }
                }
            }

            div { class: "section-title", "Appearance & Cache" span { class: "section-rule" } }
            div { class: "card settings-card",
                div { class: "setting-row",
                    div { class: "setting-info",
                        div { class: "setting-label", "UI scale" }
                        div { class: "setting-desc",
                            "Scales the interface font and layout proportions (90%–160%)."
                        }
                    }
                    div { class: "setting-ctrl",
                        div { class: "scale-ctl",
                            button {
                                class: "scale-btn",
                                onclick: move |_| app_scale_dec.set_scale(scale - 0.1),
                                "−"
                            }
                            span { class: "setting-val", "{(scale * 100.0).round() as u32}%" }
                            button {
                                class: "scale-btn",
                                onclick: move |_| app_scale_inc.set_scale(scale + 0.1),
                                "+"
                            }
                        }
                        Btn {
                            small: true,
                            kind: BtnKind::Ghost,
                            disabled: scale_is_default,
                            onclick: move |_| app_scale_reset.reset_scale(hidpi),
                            "Reset"
                        }
                    }
                }
                div { class: "setting-row",
                    div { class: "setting-info",
                        div { class: "setting-label", "Cache listings (encrypted)" }
                        div { class: "setting-desc",
                            "Persist encrypted folder listings on disk for instant navigation and offline fallback."
                        }
                    }
                    div { class: "setting-ctrl",
                        label { class: "check-row",
                            CheckBox {
                                checked: cache_enabled,
                                ontoggle: Callback::new(move |v| app_cache.set_cache_enabled(v)),
                            }
                            if cache_enabled { "Enabled" } else { "Disabled" }
                        }
                    }
                }
                div { class: "setting-row",
                    div { class: "setting-info",
                        div { class: "setting-label", "Full-res preview cache" }
                        div { class: "setting-desc",
                            "Temporary full-resolution images downloaded for 1:1 previews (LRU capped at 5 GiB)."
                        }
                    }
                    div { class: "setting-ctrl",
                        span { class: "setting-val", "{pcache_label}" }
                        Btn {
                            small: true,
                            kind: BtnKind::Ghost,
                            disabled: pcache_empty,
                            onclick: move |_| {
                                crate::modals::clear_preview_cache();
                                preview_cache_bytes.set(crate::modals::preview_cache_usage());
                            },
                            "Clear"
                        }
                    }
                }
                div { class: "setting-row",
                    div { class: "setting-info",
                        div { class: "setting-label", "Thumbnail cache" }
                        div { class: "setting-desc",
                            "Clear in-memory remote and local thumbnails so previews reload fresh."
                        }
                    }
                    div { class: "setting-ctrl",
                        Btn {
                            small: true,
                            icon: Some("trash"),
                            onclick: move |_| {
                                app_thumbs.clear_thumb_caches();
                                app_thumbs.ok("Cleared", "Thumbnail cache emptied");
                            },
                            "Clear thumbnails"
                        }
                    }
                }
                div { class: "setting-row",
                    div { class: "setting-info",
                        div { class: "setting-label", "Wire dump (persistent)" }
                        div { class: "setting-desc",
                            "Record sanitized HTTP traffic and UI invocation arguments to {wire_dump_file}. Restart to apply to HTTP traffic."
                        }
                    }
                    div { class: "setting-ctrl",
                        label { class: "check-row",
                            CheckBox {
                                checked: wire_dump_enabled,
                                ontoggle: Callback::new(move |v| app_wire_dump.set_wire_dump(v)),
                            }
                            if wire_dump_enabled { "Enabled" } else { "Disabled" }
                        }
                    }
                }
            }

            div { class: "section-title", "About & Disclaimer" span { class: "section-rule" } }
            div { class: "card settings-card",
                div { class: "setting-row",
                    div { class: "setting-info",
                        div { class: "setting-label",
                            "terabox-ui v{env!(\"CARGO_PKG_VERSION\")} · Unofficial client"
                        }
                        div { class: "setting-desc",
                            "Not affiliated with, endorsed by, or sponsored by TeraBox or Flextech. Built against TeraBox's undocumented web API, which may change or break without notice."
                        }
                    }
                }
                div { class: "setting-row",
                    div { class: "setting-info",
                        div { class: "setting-label", "Use at your own risk" }
                        div { class: "setting-desc",
                            "Provided \"as is\", without warranty of any kind. The authors accept no responsibility for data loss, rate limits, account restrictions, or Terms of Service consequences. Always keep independent backups of important files."
                        }
                    }
                }
                div { class: "setting-row",
                    div { class: "setting-info",
                        div { class: "setting-label", "Source repository" }
                        div { class: "setting-desc", "{env!(\"CARGO_PKG_REPOSITORY\")}" }
                    }
                    div { class: "setting-ctrl",
                        Btn {
                            small: true,
                            icon: Some("link"),
                            onclick: move |_| {
                                opsx::open_url(&app_repo_open, env!("CARGO_PKG_REPOSITORY"));
                            },
                            "Open on GitHub"
                        }
                        Btn {
                            small: true,
                            kind: BtnKind::Ghost,
                            icon: Some("copy"),
                            onclick: move |_| {
                                if opsx::copy(env!("CARGO_PKG_REPOSITORY")) {
                                    app_repo_copy.ok("Copied", env!("CARGO_PKG_REPOSITORY"));
                                } else {
                                    app_repo_copy.toast(
                                        ToastKind::Error,
                                        "Clipboard",
                                        Some("Couldn't copy URL".to_string()),
                                    );
                                }
                            },
                            "Copy"
                        }
                    }
                }
            }
        }
    }
}
