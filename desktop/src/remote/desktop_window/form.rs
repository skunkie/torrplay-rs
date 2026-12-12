// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Shell-owned dialogs. Only this separate, nonpersistent view loads the
//! built-in form protocol. It cannot navigate to network content or use IPC.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use tauri::{AppHandle, Manager, Window, WindowBuilder, WindowEvent};
use wry::http::{Method, Request, Response, StatusCode};

use crate::remote::{
    Failure, LABEL, Preferences, SavedServer, Target, address, connect_label, language, origin,
    settings_path,
};

const SCHEME: &str = "torrplay-dialog";
const BASE: &str = "torrplay-dialog://local/";
const LABEL_CONNECT: &str = "remote-connect";
const LABEL_PLAYBACK: &str = "remote-playback-prompt";
// Keep the CSP hash in sync with the exact script bytes.
const CONNECT_SCRIPT_POLICY: &str =
    "; script-src 'sha256-fRxpD+iIkS2tFcRaRTm5SQQQcqkbQwagZeixdQnetFs='";
const CONNECT_SCRIPT: &str = r#"const form = document.forms[0];
const address = form.elements.address;
const approval = form.elements.approval;
const panel = document.getElementById("http-approval");
form.elements.saved.addEventListener("change", () => {
  form.requestSubmit(form.querySelector('button[value="select"]'));
});
if (panel) address.addEventListener("input", () => {
  if (approval) approval.checked = false;
  panel.hidden = address.value !== address.defaultValue;
});
for (const field of [address, form.elements.name]) {
  field.addEventListener("keydown", (event) => {
    if (event.key === "Enter" && !event.isComposing) {
      event.preventDefault();
      form.requestSubmit(form.querySelector('button[value="connect"]'));
    }
  });
}"#;

thread_local! {
    static FORMS: RefCell<HashMap<&'static str, Form>> = RefCell::new(HashMap::new());
}

struct Form {
    view: wry::WebView,
    owner: Option<String>,
}

type Fields = HashMap<String, String>;
enum After {
    Stay(String),
    Close,
    Connect(Target),
    Revoked(String, tauri::Url),
}

fn allowed(uri: &str) -> bool {
    uri == BASE || cfg!(windows) && uri == "http://torrplay-dialog.local/"
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn html(fields: &str) -> String {
    html_page(fields, "", "")
}

fn html_page(fields: &str, script_policy: &str, script: &str) -> String {
    format!(
        r#"<!doctype html><html lang="{}"><head><meta charset="utf-8">
    <meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; form-action torrplay-dialog://local http://torrplay-dialog.local; base-uri 'none'{script_policy}">
    <style>
    :root {{
      color-scheme: light dark;
      font: 14px/1.4 system-ui;
      --tile: #1e293b; --field: #0f172a; --border: #334155; --text: #f1f5f9;
      --accent: #38bdf8; --accent-hover: #7dd3fc; --on-accent: #082f49; --focus: #fbbf24;
      background: var(--tile);
      color: var(--text);
    }}
    @media (prefers-color-scheme: light) {{
      :root {{
        --tile: #eef2f7; --field: #fff; --border: #cbd5e1; --text: #0f172a;
        --accent: #0277b6; --accent-hover: #0369a1; --on-accent: #fff; --focus: #b45309;
      }}
    }}
    body {{ margin: 24px; }}
    form {{ display: grid; gap: 12px; }}
    label {{ display: grid; gap: 4px; }}
    label.inline {{ display: flex; align-items: center; }}
    input, select, button {{ font: inherit; min-width: 0; }}
    input:not([type="checkbox"]), select, button {{
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 5px 9px;
      background: var(--field);
      color: inherit;
    }}
    input[type="checkbox"] {{ accent-color: var(--accent); }}
    button:disabled {{ opacity: 0.55; }}
    button:hover:not(:disabled) {{ background: var(--tile); }}
    button[value="connect"] {{
      background: var(--accent);
      border-color: transparent;
      color: var(--on-accent);
      font-weight: 600;
    }}
    button[value="connect"]:hover:not(:disabled) {{ background: var(--accent-hover); }}
    :focus-visible {{ outline: 2px solid var(--focus); outline-offset: 2px; }}
    p {{ margin: 0; overflow-wrap: anywhere; }}
    .buttons {{ display: flex; flex-wrap: wrap; gap: 8px; }}
    .profiles {{ display: grid; gap: 6px; max-height: 180px; overflow: auto; }}
    .profiles button {{ text-align: start; overflow-wrap: anywhere; }}
    </style></head><body><form method="post">{fields}</form>{script}</body></html>"#,
        language("en", "ru")
    )
}

fn field(request: &Request<Vec<u8>>) -> Option<Fields> {
    if request.method() != Method::POST || request.body().len() > 8192 {
        return None;
    }
    let body = std::str::from_utf8(request.body()).ok()?;
    // `Url` decodes application/x-www-form-urlencoded values without treating
    // the password as a navigation URL.
    let data = tauri::Url::parse("https://form.invalid/").ok()?;
    let mut data = data;
    data.set_query(Some(body));
    Some(data.query_pairs().into_owned().collect())
}

fn response(code: StatusCode, body: String) -> Response<Cow<'static, [u8]>> {
    let mut response = Response::new(Cow::Owned(body.into_bytes()));
    *response.status_mut() = code;
    response.headers_mut().insert(
        wry::http::header::CONTENT_TYPE,
        wry::http::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response.headers_mut().insert(
        wry::http::header::CACHE_CONTROL,
        wry::http::HeaderValue::from_static("no-store"),
    );
    response
}

fn show(
    app: &AppHandle,
    parent: Option<Window>,
    title: &str,
    height: f64,
    initial: String,
    server_settings: Option<std::path::PathBuf>,
    accept: impl FnMut(Fields) -> After + Send + 'static,
) -> Result<Window> {
    let label = if server_settings.is_some() {
        LABEL_CONNECT
    } else {
        LABEL_PLAYBACK
    };
    let mut builder = WindowBuilder::new(app, label)
        .title(title)
        .inner_size(520.0, height)
        .resizable(false)
        .visible(false)
        .center();
    if let Some(parent) = &parent {
        builder = builder.parent(parent)?;
    }
    let window = builder.build()?;
    let close = window.clone();
    let initial = Arc::new(Mutex::new(initial));
    let accept = Mutex::new(accept);
    let pending_connection = Arc::new(Mutex::new(None));
    let launch_after_close = pending_connection.clone();
    let builder = wry::WebViewBuilder::new();
    let builder = if let Some(path) = server_settings {
        builder.with_on_page_load_handler(move |event, uri| {
            if matches!(event, wry::PageLoadEvent::Finished)
                && allowed(&uri)
                && let Ok(prefs) = Preferences::load(&path)
            {
                refresh_server_choices(&prefs);
            }
        })
    } else {
        builder
    };
    let view = builder
        .with_incognito(true)
        .with_asynchronous_custom_protocol(SCHEME.into(), move |_, request, reply| {
            if !allowed(&request.uri().to_string()) {
                return reply.respond(response(StatusCode::FORBIDDEN, String::new()));
            }
            if request.method() == Method::GET {
                return reply.respond(response(
                    StatusCode::OK,
                    initial
                        .lock()
                        .map_or_else(|_| String::new(), |page| page.clone()),
                ));
            }
            let Some(fields) = field(&request) else {
                return reply.respond(response(StatusCode::BAD_REQUEST, String::new()));
            };
            let next = accept
                .lock()
                .map_or(After::Close, |mut accept| accept(fields));
            match next {
                After::Stay(next) => {
                    if let Ok(mut page) = initial.lock() {
                        page.clone_from(&next);
                    }
                    reply.respond(response(StatusCode::OK, next));
                }
                After::Revoked(next, url) => {
                    let app = close.app_handle().clone();
                    if app
                        .state::<crate::remote::WindowTarget>()
                        .revoke_approval(&url)
                    {
                        let initial = initial.clone();
                        // Do not destroy a controller from inside WebView2's
                        // protocol callback. Wait to respond until the remote
                        // view has been stopped on the UI thread.
                        tauri::async_runtime::spawn(async move {
                            let handle = app.clone();
                            let _ = app.run_on_main_thread(move || {
                                super::approval_removed(&handle);
                                if let Ok(mut page) = initial.lock() {
                                    page.clone_from(&next);
                                }
                                reply.respond(response(StatusCode::OK, next));
                            });
                        });
                    } else {
                        if let Ok(mut page) = initial.lock() {
                            page.clone_from(&next);
                        }
                        reply.respond(response(StatusCode::OK, next));
                    }
                }
                After::Close | After::Connect(_) => {
                    if let After::Connect(target) = next
                        && let Ok(mut pending) = pending_connection.lock()
                    {
                        *pending = Some(target);
                    }
                    let window = close.clone();
                    // Return the response before starting or destroying a native
                    // view. WebView2 enters the handler from a COM callback.
                    tauri::async_runtime::spawn(async move {
                        let dispatch = window.clone();
                        let _ = window.run_on_main_thread(move || {
                            let _ = dispatch.destroy();
                        });
                    });
                    reply.respond(response(StatusCode::OK, String::new()));
                }
            }
        })
        .with_navigation_handler(|uri| allowed(&uri))
        .with_download_started_handler(|_, _| false)
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .with_url(BASE)
        .build(&window);
    let view = match view {
        Ok(view) => view,
        Err(error) => {
            let _ = window.destroy();
            return Err(error.into());
        }
    };
    FORMS.with_borrow_mut(|forms| {
        forms.insert(
            label,
            Form {
                view,
                owner: parent.as_ref().map(|window| window.label().to_owned()),
            },
        );
    });
    if let Some(parent) = &parent {
        set_parent_enabled(parent, false);
    }
    let handle = window.app_handle().clone();
    window.on_window_event(move |event| {
        if matches!(event, WindowEvent::Destroyed) {
            FORMS.with_borrow_mut(|forms| forms.remove(label));
            let target = launch_after_close
                .lock()
                .ok()
                .and_then(|mut pending| pending.take());
            if let Some(parent) = &parent {
                let last_modal = FORMS.with_borrow(|forms| {
                    !forms
                        .values()
                        .any(|form| form.owner.as_deref() == Some(parent.label()))
                });
                if last_modal {
                    set_parent_enabled(parent, true);
                }
                let another_form_focused = [LABEL_CONNECT, LABEL_PLAYBACK]
                    .into_iter()
                    .filter(|other| *other != label)
                    .any(|other| {
                        handle
                            .get_window(other)
                            .is_some_and(|window| window.is_focused().unwrap_or(false))
                    });
                if last_modal && target.is_none() && !another_form_focused {
                    let _ = parent.set_focus();
                }
            }
            if let Some(target) = target {
                super::super::launch(&handle, Ok(target));
            }
        }
    });
    if let Err(error) = window.show().and_then(|()| window.set_focus()) {
        let _ = window.destroy();
        return Err(error.into());
    }
    Ok(window)
}

fn set_parent_enabled(parent: &Window, enabled: bool) {
    #[cfg(windows)]
    let _ = parent.set_enabled(enabled);
    #[cfg(target_os = "macos")]
    super::macos::set_parent_enabled(parent, enabled);
}

#[cfg(target_os = "macos")]
pub(in crate::remote) fn focus_owned_form(app: &AppHandle, owner: &str) -> bool {
    let form = FORMS.with_borrow(|forms| {
        [LABEL_CONNECT, LABEL_PLAYBACK]
            .into_iter()
            .filter(|label| {
                forms
                    .get(label)
                    .is_some_and(|form| form.owner.as_deref() == Some(owner))
            })
            .filter_map(|label| app.get_window(label))
            .max_by_key(|form| form.is_focused().unwrap_or(false))
    });
    if let Some(form) = form {
        let _ = form.unminimize();
        let _ = form.show();
        let _ = form.set_focus();
        true
    } else {
        false
    }
}

pub(in crate::remote) fn connect_dialog(app: &AppHandle) -> Result<()> {
    if let Some(window) = app.get_window(LABEL_CONNECT) {
        window.set_focus()?;
        return Ok(());
    }
    let path = settings_path(app)?;
    let prefs = Preferences::load(&path)?;
    let parent = app
        .get_window(LABEL)
        .filter(|window| {
            app.get_window(LABEL_PLAYBACK).is_none() && window.is_focused().unwrap_or(false)
        })
        .or_else(|| app.get_window(crate::window::MAIN_WINDOW));
    let last_connected = prefs.last_connected.as_deref();
    let name = last_connected
        .and_then(|origin| prefs.saved_server(origin))
        .map_or("", |server| server.name.as_str());
    let initial = connect_page(
        &prefs,
        last_connected.unwrap_or_default(),
        name,
        last_connected,
        None,
    );
    show(
        app,
        parent,
        connect_label(),
        460.0,
        initial,
        Some(path.clone()),
        move |fields| {
            let action = fields.get("action").map(String::as_str).unwrap_or_default();
            if action == "close" {
                return After::Close;
            }
            let input = fields
                .get("address")
                .map(String::as_str)
                .unwrap_or_default()
                .trim();
            let chosen = fields.get("saved").map(String::as_str).unwrap_or_default();
            let editing = fields
                .get("editing")
                .map(String::as_str)
                .filter(|origin| !origin.is_empty());
            let name = fields
                .get("name")
                .map(String::as_str)
                .unwrap_or_default()
                .trim();
            let Ok(mut prefs) = Preferences::load(&path) else {
                return After::Stay(connect_page(
                    &Preferences::default(),
                    input,
                    name,
                    editing,
                    Some(Failure::Settings),
                ));
            };
            if action == "new" || action == "select" && chosen.is_empty() {
                return After::Stay(connect_page(&prefs, "", "", None, None));
            }
            if action == "select" || editing.unwrap_or_default() != chosen {
                let server = prefs.saved_server(chosen);
                if server.is_none() && prefs.last_connected.as_deref() != Some(chosen) {
                    return After::Stay(connect_page(&prefs, "", "", None, None));
                }
                return After::Stay(connect_page(
                    &prefs,
                    chosen,
                    server.map_or("", |server| &server.name),
                    Some(chosen),
                    None,
                ));
            }
            if action == "remove" {
                if let Some(selected) = editing {
                    prefs
                        .saved_servers
                        .retain(|server| server.origin != selected);
                    if prefs.write(&path).is_err() {
                        let prefs = Preferences::load(&path).unwrap_or_default();
                        return After::Stay(connect_page(
                            &prefs,
                            input,
                            name,
                            editing,
                            Some(Failure::Settings),
                        ));
                    }
                }
                return After::Stay(connect_page(&prefs, "", "", None, None));
            }
            let Ok(url) = address(input) else {
                return After::Stay(connect_page(
                    &prefs,
                    input,
                    name,
                    editing,
                    Some(Failure::Address),
                ));
            };
            let canonical = origin(&url);
            let failure = match action {
                "connect" => {
                    let approved_here = fields.contains_key("approval")
                        && fields.get("approval_origin") == Some(&canonical);
                    if url.scheme() == "http" && !prefs.approved(&url) && !approved_here {
                        Some(Failure::Approval)
                    } else {
                        return After::Connect(Target {
                            allow_http: approved_here,
                            url,
                        });
                    }
                }
                "save" => {
                    let index = prefs
                        .saved_servers
                        .iter()
                        .position(|entry| Some(entry.origin.as_str()) == editing);
                    let duplicate =
                        prefs
                            .saved_servers
                            .iter()
                            .enumerate()
                            .any(|(position, entry)| {
                                entry.origin == canonical && Some(position) != index
                            });
                    if duplicate {
                        Some(Failure::Duplicate)
                    } else {
                        let item = SavedServer {
                            origin: canonical.clone(),
                            name: name.chars().take(128).collect(),
                        };
                        if let Some(index) = index {
                            prefs.saved_servers[index] = item;
                        } else {
                            prefs.saved_servers.push(item);
                        }
                        if prefs.write(&path).is_err() {
                            let prefs = Preferences::load(&path).unwrap_or_default();
                            return After::Stay(connect_page(
                                &prefs,
                                input,
                                name,
                                editing,
                                Some(Failure::Settings),
                            ));
                        }
                        return After::Stay(connect_page(
                            &prefs,
                            &canonical,
                            name,
                            Some(&canonical),
                            None,
                        ));
                    }
                }
                "revoke" => {
                    if fields.get("approval_origin") != Some(&canonical) {
                        return After::Stay(connect_page(&prefs, &canonical, name, editing, None));
                    }
                    prefs
                        .lan_http_approvals
                        .retain(|approved| approved != &canonical);
                    if prefs.write(&path).is_err() {
                        prefs = Preferences::load(&path).unwrap_or_default();
                        Some(Failure::Settings)
                    } else {
                        return After::Revoked(
                            connect_page(&prefs, &canonical, name, editing, None),
                            url,
                        );
                    }
                }
                _ => Some(Failure::Arguments),
            };
            After::Stay(connect_page(&prefs, &canonical, name, editing, failure))
        },
    )?;
    Ok(())
}

fn connect_page(
    prefs: &Preferences,
    input: &str,
    name: &str,
    editing: Option<&str>,
    failure: Option<Failure>,
) -> String {
    let options = server_options(prefs, editing);
    let warning = address(input).ok().filter(|url| url.scheme() == "http").map_or_else(String::new, |url| {
        if prefs.approved(&url) {
            format!(r#"<input type="hidden" name="approval_origin" value="{}"><p>{}</p><p>{}</p><div class="buttons"><button name="action" value="revoke">{}</button></div>"#,
                escape(&origin(&url)),
                language("Unencrypted connections are allowed for this address.", "Для этого адреса разрешены соединения без шифрования."),
                super::super::approval_notice(),
                language("Forget HTTP approval", "Отозвать разрешение на HTTP"))
        } else {
            format!(r#"<input type="hidden" name="approval_origin" value="{}">
                <label class="inline"><input type="checkbox" name="approval">{}</label><p>{}</p>"#,
                escape(&origin(&url)),
                language("Allow unencrypted connection", "Разрешить соединение без шифрования"),
                language("Others on the network can read or modify unencrypted traffic.",
                    "Другие участники сети могут читать и изменять данные без шифрования."))
        }
    });
    let warning = if warning.is_empty() {
        warning
    } else {
        format!(r#"<div id="http-approval">{warning}</div>"#)
    };
    let remove_disabled = if editing
        .and_then(|origin| prefs.saved_server(origin))
        .is_some()
    {
        ""
    } else {
        " disabled"
    };
    let fields = format!(
        r#"<input type="submit" name="action" value="connect" hidden>
        <input type="hidden" name="editing" value="{}">
        <label>{}<select name="saved">{options}</select></label>
        <button name="action" value="select" hidden></button>
        <div class="buttons"><button name="action" value="new">{}</button></div>
        <label>{}<input name="address" autofocus placeholder="https://torrplay.example" value="{}"></label>
        <label>{}<input name="name" maxlength="128" value="{}"></label>
        <div class="buttons"><button name="action" value="save">{}</button><button name="action" value="remove"{remove_disabled}>{}</button></div>
        {warning}<p role="status">{}</p>
        <div class="buttons"><button name="action" value="connect">{}</button><button name="action" value="close">{}</button></div>"#,
        escape(editing.unwrap_or_default()),
        language("Saved servers", "Сохранённые серверы"),
        language("New server", "Новый сервер"),
        language("Server address", "Адрес сервера"),
        escape(input),
        language(
            "Display name (optional)",
            "Отображаемое имя (необязательно)"
        ),
        escape(name),
        language("Save server", "Сохранить сервер"),
        language("Remove saved server", "Удалить сохранённый сервер"),
        failure.map_or("", Failure::message),
        language("Connect", "Подключиться"),
        language("Cancel", "Отмена"),
    );
    html_page(
        &fields,
        CONNECT_SCRIPT_POLICY,
        &format!("<script>{CONNECT_SCRIPT}</script>"),
    )
}

fn server_options(prefs: &Preferences, editing: Option<&str>) -> String {
    let mut options = String::from(r#"<option value=""></option>"#);
    for (origin, label) in prefs.server_choices() {
        let selected = if editing == Some(origin) {
            " selected"
        } else {
            ""
        };
        let saved = if prefs.saved_server(origin).is_some() {
            " data-bookmark"
        } else {
            ""
        };
        options.push_str(&format!(
            r#"<option value="{}"{selected}{saved}>{}</option>"#,
            escape(origin),
            escape(&label),
        ));
    }
    options
}

pub(in crate::remote) fn refresh_server_choices(prefs: &Preferences) {
    let options = serde_json::json!(server_options(prefs, None));
    FORMS.with_borrow(|forms| {
        if let Some(Form { view, .. }) = forms.get(LABEL_CONNECT) {
            // Refresh the choices without submitting or clearing the editor.
            let _ = view.evaluate_script(&format!(
                r#"(() => {{
                    const form = document.forms[0];
                    const saved = form?.elements.namedItem("saved");
                    if (!saved) return;
                    const selected = saved.value;
                    saved.innerHTML = {options};
                    saved.value = Array.from(saved.options).some(option => option.value === selected)
                        ? selected : "";
                    form.elements.editing.value = saved.value;
                    form.querySelector('button[value="remove"]').disabled =
                        !saved.selectedOptions[0]?.hasAttribute("data-bookmark");
                }})()"#
            ));
        }
    });
}

#[cfg(any(feature = "service-player", target_os = "macos"))]
pub(in crate::remote) async fn password(window: &Window, server: String) -> Result<Option<String>> {
    let fields = format!(
        r#"<p>{}</p><label>{}<input type="password" name="value" maxlength="256" required autofocus autocomplete="off"></label>"#,
        escape(&server),
        language("Password", "Пароль")
    );
    prompt(
        window,
        language("Sign in to TorrPlay", "Вход в TorrPlay"),
        210.0,
        fields,
        true,
        |value| !value.is_empty(),
    )
    .await
}

#[cfg(any(feature = "service-player", target_os = "macos"))]
pub(in crate::remote) async fn pick_profile(
    window: &Window,
    server: String,
    filename: String,
    profiles: Vec<(String, String)>,
) -> Result<Option<String>> {
    let mut options = String::new();
    for (id, name) in &profiles {
        #[cfg(windows)]
        let entry = format!(
            r#"<option value="{}">{}</option>"#,
            escape(id),
            escape(name)
        );
        #[cfg(target_os = "macos")]
        let entry = format!(
            r#"<button name="value" value="{}">{}</button>"#,
            escape(id),
            escape(name)
        );
        options.push_str(&entry);
    }
    let choose = language("Choose a profile", "Выберите профиль");
    #[cfg(windows)]
    let controls = format!(
        r#"<label>{}<select name="value" required autofocus><option value="">{choose}</option>{options}</select></label>"#,
        language("Profile", "Профиль")
    );
    #[cfg(target_os = "macos")]
    let controls = format!(
        r#"<input type="hidden" name="action" value="submit"><p>{choose}</p><div class="profiles">{options}</div>"#,
    );
    let fields = format!(
        "<p>{}</p><p>{}</p><p>{}</p>{controls}",
        escape(&server),
        escape(&filename),
        language(
            "Pause playback in the web interface and let it save progress before continuing.",
            "Перед запуском поставьте видео в веб-интерфейсе на паузу и дождитесь сохранения позиции."
        ),
    );
    prompt(
        window,
        crate::remote::playback::play_label(),
        if cfg!(windows) { 310.0 } else { 420.0 },
        fields,
        cfg!(windows),
        move |value| profiles.iter().any(|(id, _)| id == value),
    )
    .await
}

#[cfg(any(feature = "service-player", target_os = "macos"))]
async fn prompt(
    parent: &Window,
    title: &'static str,
    height: f64,
    fields: String,
    continue_button: bool,
    validate: impl Fn(&str) -> bool + Send + 'static,
) -> Result<Option<String>> {
    use tokio::sync::oneshot;
    let (answer, wait) = oneshot::channel();
    let (opened, opened_wait) = oneshot::channel();
    let parent_window = parent.clone();
    parent.run_on_main_thread(move || {
        if answer.is_closed() {
            return;
        }
        let submitted = Arc::new(Mutex::new(None));
        let submit = Arc::clone(&submitted);
        let next = if continue_button {
            format!(
                r#"<button name="action" value="submit">{}</button>"#,
                language("Continue", "Продолжить")
            )
        } else {
            String::new()
        };
        let fields = html(&format!(
            r#"{fields}<div class="buttons">{next}
            <button name="action" value="cancel" formnovalidate>{}</button></div>"#,
            language("Cancel", "Отмена")
        ));
        let result = show(
            parent_window.app_handle(),
            Some(parent_window.clone()),
            title,
            height,
            fields.clone(),
            None,
            move |mut values| {
                let value = if values.get("action").is_some_and(|v| v == "submit") {
                    let Some(value) = values.remove("value").filter(|value| validate(value)) else {
                        return After::Stay(fields.clone());
                    };
                    Some(value)
                } else {
                    None
                };
                if let Ok(mut submitted) = submit.lock() {
                    *submitted = value;
                }
                After::Close
            },
        );
        if let Ok(window) = &result {
            let answer = Mutex::new(Some(answer));
            window.on_window_event(move |event| {
                // The next playback prompt may reuse this label immediately.
                if matches!(event, WindowEvent::Destroyed)
                    && let Ok(mut answer) = answer.lock()
                    && let Some(answer) = answer.take()
                {
                    let _ = answer.send(submitted.lock().ok().and_then(|mut value| value.take()));
                }
            });
        }
        // If cancellation won before the dispatch returned, close this form.
        if let Err(Ok(window)) = opened.send(result) {
            let _ = window.destroy();
        }
    })?;
    struct CloseForm(Window);
    impl Drop for CloseForm {
        fn drop(&mut self) {
            let window = self.0.clone();
            let _ = self.0.run_on_main_thread(move || {
                let _ = window.destroy();
            });
        }
    }
    let _form = CloseForm(opened_wait.await??);
    Ok(wait.await.unwrap_or(None))
}
