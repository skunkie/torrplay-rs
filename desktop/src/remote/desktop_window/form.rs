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
const LABEL_APPROVAL: &str = "remote-approval";
const MAX_BODY: usize = 8192;
const LABEL_CONNECT: &str = "remote-connect";
// Keep the CSP hash in sync with the exact script bytes.
const CONNECT_SCRIPT_POLICY: &str =
    "; script-src 'sha256-WufbE2iEMdL4ibtd6oSMn0D0t9aAymW1EN9VtE9EUQY='";
const CONNECT_SCRIPT: &str = r#"const form = document.forms[0];
const address = form.elements.address;
const approval = form.elements.approval;
const panel = document.getElementById("http-approval");
const pending = document.getElementById("http-pending");
const remembered = document.getElementById("http-remembered");
const revoke = form.querySelector('button[value="revoke"]');
let approved = new Set(JSON.parse(panel.dataset.approved));
function privateOrigin(value) {
  // Only offer consent for literal private IPv4 and unique-local IPv6 addresses.
  // The shell still validates the draft and every submitted decision.
  if (!/^http:\/\/(?:\[[0-9a-f:.]+\]|(?:0|[1-9]\d{0,2})(?:\.(?:0|[1-9]\d{0,2})){3})(?::\d*)?\/?$/i.test(value)) return "";
  try {
    const { hostname, origin } = new URL(value);
    return /^(?:10\.|172\.(?:1[6-9]|2\d|3[01])\.|192\.168\.|\[f[cd][0-9a-f]{2}:)/.test(hostname) ? origin : "";
  } catch {
    return "";
  }
}
function updateApproval() {
  const selected = privateOrigin(address.value.trim());
  const active = approved.has(selected);
  panel.hidden = !selected;
  pending.hidden = !selected || active;
  remembered.hidden = !active;
  approval.disabled = pending.hidden;
  if (approval.disabled) approval.checked = false;
  revoke.disabled = remembered.hidden;
  form.elements.approval_origin.value = selected;
  const error = form.querySelector("[data-approval-error]");
  if (active && error) error.textContent = "";
}
form.addEventListener("submit", (event) => {
  if (event.submitter?.value === "close") {
    for (const field of form.elements) {
      if (field !== event.submitter) field.disabled = true;
    }
    return;
  }
  const data = new FormData(form);
  if (event.submitter) data.append("action", event.submitter.value);
  const status = form.querySelector("[role=status]");
  if (new URLSearchParams(data).toString().length > Number(status.dataset.maxBody)) {
    event.preventDefault();
    status.textContent = status.dataset.invalidAddress;
    address.focus();
  }
});
form.elements.saved.addEventListener("change", () => {
  form.requestSubmit(form.querySelector('button[value="select"]'));
});
address.addEventListener("input", () => {
  approval.checked = false;
  const error = form.querySelector("[data-approval-error]");
  if (error) error.textContent = "";
  updateApproval();
});
form.addEventListener("torrplay-approvals-changed", (event) => {
  approved = new Set(event.detail);
  updateApproval();
});
updateApproval();
for (const field of [address, form.elements.name]) {
  field.addEventListener("keydown", (event) => {
    if (event.key === "Enter" && !event.isComposing) {
      event.preventDefault();
      form.requestSubmit(form.querySelector('button[value="connect"]'));
    }
  });
}"#;

thread_local! {
    static APPROVAL_FORM: RefCell<Option<Form>> = const { RefCell::new(None) };
    static CONNECT_FORM: RefCell<Option<Form>> = const { RefCell::new(None) };
}

struct Form {
    view: wry::WebView,
    #[cfg(target_os = "macos")]
    owner: Option<String>,
}

type Fields = HashMap<String, String>;
enum Purpose {
    Connect(std::path::PathBuf),
    Approval,
}

enum After {
    Edit,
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
    body {{ margin: 0; }}
    form {{
      box-sizing: border-box;
      min-height: 100vh;
      padding: 18px 20px;
      display: flex;
      flex-direction: column;
      gap: 12px;
    }}
    .servers {{ position: relative; }}
    label {{ display: grid; grid-template-columns: minmax(0, 1fr); gap: 4px; font-weight: 500; }}
    label.inline {{ display: flex; align-items: center; gap: 6px; }}
    input, select, button {{ font: inherit; font-weight: 400; min-width: 0; }}
    input:not([type="checkbox"]), select, button {{
      border: 1px solid var(--border);
      box-sizing: border-box;
      min-height: 32px;
      border-radius: 7px;
      padding: 5px 10px;
      background: var(--field);
      color: inherit;
    }}
    input[name="address"], input[name="name"], select {{ appearance: none; width: 100%; height: 32px; }}
    select {{ overflow: hidden; text-overflow: ellipsis; }}
    .servers select {{ padding-right: 30px; }}
    .servers::after {{
      content: "";
      position: absolute;
      right: 13px;
      bottom: 14px;
      width: 6px;
      height: 6px;
      border: solid currentColor;
      border-width: 0 2px 2px 0;
      transform: rotate(45deg);
      pointer-events: none;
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
    input:focus-visible, select:focus-visible {{ outline-offset: -2px; }}
    p {{ margin: 0; overflow-wrap: anywhere; }}
    form:has(.servers) p {{ font-size: 13px; }}
    [role="status"]:empty {{ display: none; }}
    #http-approval {{ border-top: 1px solid var(--border); padding-top: 10px; }}
    #http-remembered p:first-child {{ font-weight: 600; }}
    #http-approval p + p, #http-pending p {{ margin-top: 4px; }}
    #http-remembered .buttons {{ margin-top: 8px; }}
    .buttons {{ display: flex; flex-wrap: wrap; gap: 8px; }}
    form > .buttons:last-child {{ margin-top: auto; justify-content: flex-end; }}
    form > .buttons:last-child button {{ min-width: 84px; }}
    @media (max-width: 400px) {{
      form {{ padding: 14px; gap: 9px; }}
    }}
    </style></head><body><form method="post">{fields}</form>{script}</body></html>"#,
        language("en", "ru")
    )
}

fn field(request: &Request<Vec<u8>>) -> Option<Fields> {
    if request.method() != Method::POST || request.body().len() > MAX_BODY {
        return None;
    }
    let body = std::str::from_utf8(request.body()).ok()?;
    let mut data = tauri::Url::parse("https://form.invalid/").ok()?;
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
    purpose: Purpose,
    accept: impl FnMut(Fields) -> After + Send + 'static,
) -> Result<Window> {
    let approval = matches!(purpose, Purpose::Approval);
    let (label, slot) = if approval {
        (LABEL_APPROVAL, &APPROVAL_FORM)
    } else {
        (LABEL_CONNECT, &CONNECT_FORM)
    };
    // WebView2 needs a writable data directory even in private mode. Its
    // default is beside the executable, under Program Files for MSI installs.
    #[cfg(windows)]
    let mut context = {
        let directory = app.path().app_local_data_dir()?.join("dialog-webview");
        std::fs::create_dir_all(&directory)?;
        wry::WebContext::new(Some(directory))
    };
    #[cfg(windows)]
    let webview = wry::WebViewBuilder::new_with_web_context(&mut context);
    #[cfg(target_os = "macos")]
    let webview = wry::WebViewBuilder::new();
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
    let pending = Arc::new(Mutex::new(After::Close));
    let after_close = pending.clone();
    let view = webview
        .with_on_page_load_handler(move |event, uri| {
            if matches!(event, wry::PageLoadEvent::Finished)
                && allowed(&uri)
                && let Purpose::Connect(path) = &purpose
                && let Ok(prefs) = Preferences::load(path)
            {
                refresh_preferences(&prefs);
            }
        })
        .with_incognito(true)
        .with_asynchronous_custom_protocol(SCHEME.into(), move |_, request, reply| {
            if !allowed(&request.uri().to_string()) {
                return reply.respond(response(StatusCode::FORBIDDEN, String::new()));
            }
            let Some(fields) = field(&request) else {
                return reply.respond(response(
                    StatusCode::OK,
                    initial
                        .lock()
                        .map_or_else(|_| String::new(), |page| page.clone()),
                ));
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
                After::Close | After::Edit | After::Connect(_) => {
                    if let Ok(mut pending) = pending.lock() {
                        *pending = next;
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
            #[cfg(windows)]
            if let wry::Error::WebView2Error(webview2_com::Error::WindowsError(cause)) = &error {
                tracing::warn!(hresult = ?cause.code(), "could not create the dialog WebView2 control");
            }
            let _ = window.destroy();
            return Err(error.into());
        }
    };
    slot.with_borrow_mut(|form| {
        *form = Some(Form {
            view,
            #[cfg(target_os = "macos")]
            owner: parent.as_ref().map(|window| window.label().to_owned()),
        });
    });
    if let Some(parent) = &parent {
        set_parent_enabled(parent, false);
    }
    let handle = window.app_handle().clone();
    window.on_window_event(move |event| {
        if matches!(event, WindowEvent::Destroyed) {
            drop(slot.with_borrow_mut(Option::take));
            let next = after_close.lock().map_or(After::Close, |mut pending| {
                std::mem::replace(&mut *pending, After::Close)
            });
            if let Some(parent) = &parent {
                set_parent_enabled(parent, true);
                if !matches!(next, After::Connect(_)) {
                    let _ = parent.set_focus();
                }
            }
            if approval {
                super::approval_prompt_closed(matches!(next, After::Edit));
            } else if let After::Connect(target) = next {
                super::super::launch(&handle, Ok(target));
            } else {
                super::restore_approval_prompt();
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
    let form = [
        (&CONNECT_FORM, LABEL_CONNECT),
        (&APPROVAL_FORM, LABEL_APPROVAL),
    ]
    .into_iter()
    .find_map(|(slot, label)| {
        slot.with_borrow(|form| {
            form.as_ref()
                .filter(|form| form.owner.as_deref() == Some(owner))
                .and_then(|_| app.get_window(label))
        })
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

pub(super) fn approval_prompt(parent: &Window, title: &str) -> Result<()> {
    let fields = format!(
        r#"<p>{}</p><div class="buttons"><button name="action" value="edit" autofocus>{}</button><button name="action" value="close">{}</button></div>"#,
        escape(Failure::Approval.message()),
        escape(connect_label()),
        language("Close", "Закрыть"),
    );
    show(
        parent.app_handle(),
        Some(parent.clone()),
        title,
        180.0,
        html_page(&fields, "", ""),
        Purpose::Approval,
        |fields| match fields.get("action").map(String::as_str) {
            Some("edit") => After::Edit,
            _ => After::Close,
        },
    )?;
    Ok(())
}

pub(super) fn dismiss_approval(app: &AppHandle) {
    if let Some(prompt) = app.get_window(LABEL_APPROVAL) {
        let _ = prompt.destroy();
    }
}

pub(in crate::remote) fn connect_dialog(
    app: &AppHandle,
    failed: Option<&str>,
) -> Result<(), Failure> {
    if let Some(window) = app.get_window(LABEL_CONNECT) {
        window.set_focus().map_err(|_| Failure::Dialog)?;
        return Ok(());
    }
    let path = settings_path(app).map_err(Failure::settings)?;
    let prefs = Preferences::load(&path).map_err(Failure::settings)?;
    let parent = app
        .get_window(LABEL)
        .filter(|window| failed.is_none() && window.is_focused().unwrap_or(false))
        .or_else(|| app.get_window(crate::window::MAIN_WINDOW));
    let handle = app.clone();
    let (input, selection) = prefs.initial_server(failed);
    let name = selection
        .and_then(|origin| prefs.saved_server(origin))
        .map_or("", |server| server.name.as_str());
    let initial = connect_page(&prefs, input, name, selection, None);
    show(
        app,
        parent,
        connect_label(),
        540.0,
        initial,
        Purpose::Connect(path.clone()),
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
            let mut prefs = match Preferences::load(&path) {
                Ok(prefs) => prefs,
                Err(error) => {
                    return After::Stay(connect_page(
                        &Preferences::default(),
                        input,
                        name,
                        editing,
                        Some(Failure::settings(error)),
                    ));
                }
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
                    crate::remote::refresh_window_title(&handle, Some(&prefs));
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
                        crate::remote::refresh_window_title(&handle, Some(&prefs));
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
                    if let Ok(warning) = prefs.forget_approval(&url, |next| next.write(&path)) {
                        return After::Revoked(
                            connect_page(&prefs, &canonical, name, editing, warning),
                            url,
                        );
                    }
                    prefs = Preferences::load(&path).unwrap_or_default();
                    Some(Failure::Settings)
                }
                _ => Some(Failure::Arguments),
            };
            After::Stay(connect_page(&prefs, &canonical, name, editing, failure))
        },
    )
    .map_err(|_| Failure::Dialog)?;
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
    let http = address(input).ok().filter(|url| url.scheme() == "http");
    let initial_origin = http.as_ref().map_or_else(String::new, origin);
    let approved = http.as_ref().is_some_and(|url| prefs.approved(url));
    let pending = http.is_some() && !approved;
    let warning = format!(
        r#"<div id="http-approval" data-approved="{}"{}>
        <input type="hidden" name="approval_origin" value="{}">
        <div id="http-pending"{}>
          <label class="inline"><input type="checkbox" name="approval"{}>{}</label><p>{}</p>
        </div>
        <div id="http-remembered"{}>
          <p>{}</p><p>{}</p><div class="buttons"><button name="action" value="revoke"{}>{}</button></div>
        </div></div>"#,
        escape(&serde_json::json!(prefs.lan_http_approvals).to_string()),
        if http.is_none() { " hidden" } else { "" },
        escape(&initial_origin),
        if pending { "" } else { " hidden" },
        if pending { "" } else { " disabled" },
        language(
            "Allow unencrypted connection",
            "Разрешить соединение без шифрования"
        ),
        super::super::lan_http_disclosure(),
        if approved { "" } else { " hidden" },
        super::super::approval_status(),
        super::super::approval_notice(),
        if approved { "" } else { " disabled" },
        language("Forget HTTP approval", "Отозвать разрешение на HTTP"),
    );
    let remove_disabled = if editing
        .and_then(|origin| prefs.saved_server(origin))
        .is_some()
    {
        ""
    } else {
        " disabled"
    };
    let approval_error = if matches!(failure, Some(Failure::Approval)) {
        " data-approval-error"
    } else {
        ""
    };
    let fields = format!(
        r#"<input type="submit" name="action" value="connect" hidden>
        <input type="hidden" name="editing" value="{}">
        <label class="servers">{}<select name="saved">{options}</select></label>
        <button name="action" value="select" hidden></button>
        <label>{}<input name="address" autofocus placeholder="https://torrplay.example" value="{}"></label>
        <label>{}<input name="name" maxlength="128" value="{}"></label>
        <div class="buttons"><button name="action" value="new">{}</button><button name="action" value="save">{}</button><button name="action" value="remove"{remove_disabled}>{}</button></div>
        <p>{}</p>{warning}<p role="status" data-max-body="{MAX_BODY}" data-invalid-address="{}"{approval_error}>{}</p>
        <div class="buttons"><button name="action" value="close">{}</button><button name="action" value="connect">{}</button></div>"#,
        escape(editing.unwrap_or_default()),
        language("Saved servers", "Сохранённые серверы"),
        language("Server address", "Адрес сервера"),
        escape(input),
        language(
            "Display name (optional)",
            "Отображаемое имя (необязательно)"
        ),
        escape(name),
        language("New server", "Новый сервер"),
        language("Save server", "Сохранить сервер"),
        language("Remove saved server", "Удалить сохранённый сервер"),
        super::super::playback_disclosure(),
        escape(Failure::Address.message()),
        failure.map_or("", Failure::message),
        language("Cancel", "Отмена"),
        language("Connect", "Подключиться"),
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

pub(in crate::remote) fn refresh_preferences(prefs: &Preferences) {
    let options = serde_json::json!(server_options(prefs, None));
    let approved = serde_json::json!(prefs.lan_http_approvals);
    CONNECT_FORM.with_borrow(|form| {
        if let Some(Form { view, .. }) = form.as_ref() {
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
                    form.dispatchEvent(new CustomEvent("torrplay-approvals-changed", {{
                        detail: {approved}
                    }}));
                }})()"#
            ));
        }
    });
}
