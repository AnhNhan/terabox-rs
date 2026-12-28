//! Accounts: the active session's facts, every registered profile, and credential sign-in
//! (with the server's code and captcha challenges answered inline). The challenge loop mirrors
//! the CLI's bounded one; the password lives only in this form's state and is cleared the moment
//! a session is earned.

use base64::Engine;
use dioxus_native::prelude::*;
use terabox_core::ops::LoginStep;

use crate::fmt;
use crate::state::{App, Modal};
use crate::ui::{Btn, BtnKind, Check, Icon, IconBtn, Spinner, TextInput};

#[derive(Clone, PartialEq)]
enum Stage {
    Form,
    Busy,
    Code { profile: String },
    Captcha { profile: String, image: String },
}

#[component]
pub fn AccountsView() -> Element {
    let app = use_context::<App>();
    let account = app.account.read().clone();

    // Sign-in form state. The password is held here, never in a global, and cleared on success.
    let email = use_signal(String::new);
    let password = use_signal(String::new);
    let name = use_signal(String::new);
    let save = use_signal(|| false);
    let mut stage = use_signal(|| Stage::Form);
    let mut error = use_signal(|| None::<String>);
    let code = use_signal(String::new);
    let answer = use_signal(String::new);

    let app_refresh = app.clone();
    let status = account.status.clone();

    rsx! {
        div { class: "view-head",
            div {
                div { class: "view-title", "Accounts" }
                div { class: "view-sub", "Profiles share one install; one of them is active" }
            }
            div { class: "head-actions",
                Btn {
                    kind: BtnKind::Ghost,
                    small: true,
                    icon: Some("refresh"),
                    onclick: move |_| app_refresh.refresh_account(),
                    "Refresh"
                }
            }
        }
        div { class: "view-body",
            // ---- active session ----
            if let Some(s) = &status {
                div { class: "card status-card",
                    div { class: "avatar lg", "{fmt::initial(&s.profile)}" }
                    div { style: "min-width: 0; flex: 1",
                        div { class: "status-email", "{s.profile}" }
                        div { class: "status-sub",
                            span { class: "badge amber", "active" }
                            if let Some(u) = &s.username {
                                span { class: "badge", "{u}" }
                            }
                            span { class: "badge", "{s.tier}" }
                            span { "signed in {fmt::date(s.signed_in_at.max(0) as u64)}" }
                            span { "secrets: {s.secret_store}" }
                        }
                    }
                    if let (Some(used), Some(total)) = (s.quota_used, s.quota_total) {
                        div { class: "status-quota",
                            div { class: "quota",
                                div { class: "quota-label",
                                    span { "{fmt::bytes(used)} used" }
                                    span { "{fmt::bytes(total)}" }
                                }
                                crate::ui::Bar {
                                    frac: if total > 0 { used as f64 / total as f64 } else { 0.0 },
                                    thin: true,
                                }
                            }
                        }
                    }
                }
            } else {
                div { class: "card status-card",
                    div { class: "avatar lg idle", Icon { name: "user", size: 22 } }
                    div { style: "min-width: 0; flex: 1",
                        div { class: "status-email", "No active account" }
                        div { class: "status-sub",
                            {account.error.clone().unwrap_or_else(|| "Sign in below. Share links can be read without an account.".to_string())}
                        }
                    }
                }
            }

            // ---- profiles ----
            if !account.profiles.is_empty() {
                div { class: "section-title", "Profiles" span { class: "section-rule" } }
                for p in account.profiles.clone() {
                    {
                        let app_switch = app.clone();
                        let app_status = app.clone();
                        let mut app_logout = app.clone();
                        let pname = p.profile.clone();
                        let pname2 = p.profile.clone();
                        let pname3 = p.profile.clone();
                        let active = p.active;
                        let signed_in = p.signed_in;
                        rsx! {
                            div { class: "profile-row", key: "{p.profile}",
                                div { class: "avatar", class: if !signed_in { "idle" }, "{fmt::initial(&p.profile)}" }
                                div { style: "min-width: 0; flex: 1",
                                    div { class: "profile-name",
                                        "{p.profile}"
                                        if active { span { class: "badge amber", "active" } }
                                        if signed_in {
                                            span { class: "badge teal", "signed in" }
                                        } else {
                                            span { class: "badge coral", "challenge pending" }
                                        }
                                    }
                                    div { class: "profile-email",
                                        if let Some(u) = &p.username {
                                            "{u} · {p.secret_store}"
                                        } else {
                                            "{p.secret_store}"
                                        }
                                    }
                                }
                                div { class: "profile-actions",
                                    if !active {
                                        Btn {
                                            small: true,
                                            icon: Some("switch"),
                                            onclick: move |_| {
                                                let Some(ops) = app_switch.ops() else { return };
                                                match ops.auth_switch(&pname) {
                                                    Ok(_) => {
                                                        app_switch.clear_thumb_caches();
                                                        app_switch.reset_drive_for_profile(&pname);
                                                        app_switch.ok("Switched", format!("active account is now {pname}"));
                                                        app_switch.refresh_account();
                                                        app_switch.bump_drive();
                                                        app_switch.bump_trash();
                                                        app_switch.bump_shares();
                                                    }
                                                    Err(e) => app_switch.fail(&e),
                                                }
                                            },
                                            "Use"
                                        }
                                    }
                                    IconBtn {
                                        icon: "refresh",
                                        onclick: move |_| {
                                            let Some(ops) = app_status.ops() else { return };
                                            let app = app_status.clone();
                                            let pname = pname2.clone();
                                            spawn(async move {
                                                match ops.auth_status(Some(&pname)).await {
                                                    Ok(s) => app.ok(
                                                        format!("{pname}: {}", s.tier),
                                                        match (s.quota_used, s.quota_total) {
                                                            (Some(u), Some(t)) => format!("{} of {} used", fmt::bytes(u), fmt::bytes(t)),
                                                            _ => "session is valid".to_string(),
                                                        },
                                                    ),
                                                    Err(e) => app.fail(&e),
                                                }
                                            });
                                        },
                                    }
                                    IconBtn {
                                        icon: "logout",
                                        danger: true,
                                        onclick: move |_| app_logout.modal.set(Modal::Logout { profile: pname3.clone() }),
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // ---- add an account ----
            div { class: "section-title", "Add an account" span { class: "section-rule" } }
            div { class: "card auth-panel",
                {
                    let app = app.clone();
                    let current = stage.read().clone();
                    match current {
                        Stage::Busy => rsx! {
                            div { class: "empty", style: "min-height: 140px",
                                Spinner { size: 24 }
                                div { class: "empty-sub", "Talking to the passport service…" }
                            }
                        },
                        Stage::Code { profile } => {
                            let app_submit = app.clone();
                            let profile_submit = profile.clone();
                            rsx! {
                                div { class: "warn-box",
                                    Icon { name: "key", size: 16 }
                                    span { "The server sent a verification code to {profile}. Enter it to finish signing in." }
                                }
                                div { class: "field",
                                    div { class: "field-label", "Verification code" }
                                    TextInput {
                                        value: code,
                                        mono: true,
                                        placeholder: "6-digit code",
                                        onenter: Callback::new(move |_| {
                                            submit_code(&app_submit, &profile_submit, &code, &password, &save, &mut stage, &mut error);
                                        }),
                                    }
                                }
                                if let Some(e) = error() {
                                    div { class: "form-error", Icon { name: "alert", size: 15 } span { "{e}" } }
                                }
                                div { style: "display: flex; gap: 9px; justify-content: flex-end",
                                    Btn {
                                        kind: BtnKind::Ghost,
                                        onclick: move |_| stage.set(Stage::Form),
                                        "Back"
                                    }
                                    Btn {
                                        kind: BtnKind::Primary,
                                        icon: Some("check"),
                                        onclick: move |_| {
                                            submit_code(&app, &profile, &code, &password, &save, &mut stage, &mut error);
                                        },
                                        "Verify"
                                    }
                                }
                            }
                        }
                        Stage::Captcha { profile, image } => {
                            let app_submit = app.clone();
                            let profile_submit = profile.clone();
                            rsx! {
                                div { class: "warn-box",
                                    Icon { name: "image", size: 16 }
                                    span { "The server raised an image challenge for {profile}. Type what it shows." }
                                }
                                img { class: "captcha-img", src: "{image}", alt: "captcha challenge" }
                                div { class: "field",
                                    div { class: "field-label", "Captcha answer" }
                                    TextInput {
                                        value: answer,
                                        mono: true,
                                        placeholder: "characters in the image",
                                        onenter: Callback::new(move |_| {
                                            submit_captcha(&app_submit, &profile_submit, &answer, &password, &save, &mut stage, &mut error);
                                        }),
                                    }
                                }
                                if let Some(e) = error() {
                                    div { class: "form-error", Icon { name: "alert", size: 15 } span { "{e}" } }
                                }
                                div { style: "display: flex; gap: 9px; justify-content: flex-end",
                                    Btn {
                                        kind: BtnKind::Ghost,
                                        onclick: move |_| stage.set(Stage::Form),
                                        "Back"
                                    }
                                    Btn {
                                        kind: BtnKind::Primary,
                                        icon: Some("check"),
                                        onclick: move |_| {
                                            submit_captcha(&app, &profile, &answer, &password, &save, &mut stage, &mut error);
                                        },
                                        "Submit"
                                    }
                                }
                            }
                        }
                        Stage::Form => {
                            let app_submit = app.clone();
                            rsx! {
                                if let Some(e) = error() {
                                    div { class: "form-error", Icon { name: "alert", size: 15 } span { "{e}" } }
                                }
                                div { class: "field",
                                    div { class: "field-label", "Email" }
                                    TextInput { value: email, placeholder: "you@example.com" }
                                }
                                div { class: "field",
                                    div { class: "field-label", "Password" }
                                    TextInput { value: password, password: true, placeholder: "********" }
                                }
                                div { class: "field",
                                    div { class: "field-label", "Profile name (optional)" }
                                    TextInput { value: name, mono: true, placeholder: "derived from the email when empty" }
                                }
                                Check { checked: save, label: "Store the password so an expired session can refresh itself".to_string() }
                                div { style: "display: flex; justify-content: flex-end; margin-top: 14px",
                                    Btn {
                                        kind: BtnKind::Primary,
                                        icon: Some("key"),
                                        onclick: move |_| {
                                            submit_login(&app_submit, &email, &password, &name, &save, &mut stage, &mut error);
                                        },
                                        "Sign in"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// One place that decides what a `LoginStep` means for the form, so every entry point
/// (login, code, captcha) lands the same way.
fn settle(
    app: &App,
    step: LoginStep,
    profile: String,
    password: &mut Signal<String>,
    stage: &mut Signal<Stage>,
) {
    match step {
        LoginStep::Authenticated(_) => {
            password.set(String::new());
            stage.set(Stage::Form);
            app.clear_thumb_caches();
            app.ok("Signed in", format!("profile {profile} is active"));
            app.refresh_account();
            app.bump_drive();
            app.bump_trash();
            app.bump_shares();
        }
        LoginStep::NeedsCode { .. } => stage.set(Stage::Code { profile }),
        LoginStep::NeedsCaptcha { image, .. } => {
            let mime = if image.starts_with(&[0xff, 0xd8, 0xff]) {
                "image/jpeg"
            } else {
                "image/png"
            };
            let uri = format!(
                "data:{mime};base64,{}",
                base64::engine::general_purpose::STANDARD.encode(&image)
            );
            stage.set(Stage::Captcha {
                profile,
                image: uri,
            });
        }
    }
}

fn fail_form(
    e: terabox_core::error::TeraBoxError,
    stage: &mut Signal<Stage>,
    error: &mut Signal<Option<String>>,
) {
    stage.set(Stage::Form);
    error.set(Some(match e.hint() {
        Some(h) => format!("{e} — {h}"),
        None => e.to_string(),
    }));
}

#[allow(clippy::too_many_arguments)]
fn submit_login(
    app: &App,
    email: &Signal<String>,
    password: &Signal<String>,
    name: &Signal<String>,
    save: &Signal<bool>,
    stage: &mut Signal<Stage>,
    error: &mut Signal<Option<String>>,
) {
    let addr = email.peek().trim().to_string();
    let secret = password.peek().clone();
    if addr.is_empty() || secret.is_empty() {
        error.set(Some("Email and password are both needed.".to_string()));
        return;
    }
    let as_name = {
        let n = name.peek().trim().to_string();
        (!n.is_empty()).then_some(n)
    };
    let Some(ops) = app.ops() else { return };
    stage.set(Stage::Busy);
    error.set(None);
    let app = app.clone();
    let mut password = *password;
    let save = *save;
    let mut stage = *stage;
    let mut error = *error;
    spawn(async move {
        match ops
            .auth_login(&addr, as_name.as_deref(), false, &secret, save())
            .await
        {
            Ok((profile, step)) => settle(&app, step, profile, &mut password, &mut stage),
            Err(e) => fail_form(e, &mut stage, &mut error),
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn submit_code(
    app: &App,
    profile: &str,
    code: &Signal<String>,
    password: &Signal<String>,
    save: &Signal<bool>,
    stage: &mut Signal<Stage>,
    error: &mut Signal<Option<String>>,
) {
    let code = code.peek().trim().to_string();
    if code.is_empty() {
        error.set(Some("Enter the code the server sent.".to_string()));
        return;
    }
    let Some(ops) = app.ops() else { return };
    stage.set(Stage::Busy);
    error.set(None);
    let app = app.clone();
    let profile = profile.to_string();
    let mut password = *password;
    let _ = save;
    let mut stage = *stage;
    let mut error = *error;
    spawn(async move {
        match ops.auth_resume_code(Some(&profile), &code).await {
            Ok((profile, step)) => settle(&app, step, profile, &mut password, &mut stage),
            Err(e) => fail_form(e, &mut stage, &mut error),
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn submit_captcha(
    app: &App,
    profile: &str,
    answer: &Signal<String>,
    password: &Signal<String>,
    save: &Signal<bool>,
    stage: &mut Signal<Stage>,
    error: &mut Signal<Option<String>>,
) {
    let answer = answer.peek().trim().to_string();
    let secret = password.peek().clone();
    if answer.is_empty() {
        error.set(Some("Type the characters in the image.".to_string()));
        return;
    }
    if secret.is_empty() {
        // A captcha answer resubmits credentials; without them there is nothing to send.
        error.set(Some(
            "The password is no longer held — go back and sign in again.".to_string(),
        ));
        return;
    }
    let Some(ops) = app.ops() else { return };
    stage.set(Stage::Busy);
    error.set(None);
    let app = app.clone();
    let profile = profile.to_string();
    let mut password = *password;
    let save = *save;
    let mut stage = *stage;
    let mut error = *error;
    spawn(async move {
        match ops
            .auth_captcha(Some(&profile), &secret, &answer, save())
            .await
        {
            Ok((profile, step)) => settle(&app, step, profile, &mut password, &mut stage),
            Err(e) => fail_form(e, &mut stage, &mut error),
        }
    });
}
