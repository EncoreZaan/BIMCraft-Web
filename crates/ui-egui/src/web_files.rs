//! Files in a browser tab: there is no disk and no path, only bytes. A file the picker
//! gives is read into memory and kept here under its name, so the rest of the window can
//! go on naming it by that name (a `PathBuf` that is only a name) until whatever opens it
//! takes the bytes. Saving is a download of bytes. The project being worked on is also
//! kept in the browser's own storage (IndexedDB, through the page's `bimcraftStore`
//! bridge in `index.html`), so closing the tab does not lose it: the web entry restores
//! it on the next start, unless the address asks for the sample or an empty project.

#![cfg(target_arch = "wasm32")]

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bimcraft_core::engine::Session;
use bimcraft_core::model::Model;
use wasm_bindgen::prelude::*;
use web_time::Instant;

/// Files picked or dropped, by name, waiting for whatever opens them.
thread_local! {
    static PICKED: RefCell<HashMap<PathBuf, Vec<u8>>> = RefCell::new(HashMap::new());
}

/// Keep `bytes` under `name`; the name as a path is what the window calls the file.
pub(crate) fn stash(name: &str, bytes: Vec<u8>) -> PathBuf {
    let path = PathBuf::from(name);
    PICKED.with(|p| p.borrow_mut().insert(path.clone(), bytes));
    path
}

/// The bytes kept under `path`'s name, taken out: a file is opened once.
pub(crate) fn take(path: &Path) -> Option<Vec<u8>> {
    PICKED.with(|p| p.borrow_mut().remove(path))
}

/// Whether bytes are kept under `path`'s name (a picked file, not a disk path).
thread_local! {
    /// Files dropped on the tab, read and waiting for the app to open them.
    static QUEUED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn queue_open(path: PathBuf) {
    QUEUED.with(|q| q.borrow_mut().push(path));
}

pub(crate) fn take_queued() -> Vec<PathBuf> {
    QUEUED.with(|q| std::mem::take(&mut *q.borrow_mut()))
}

pub(crate) fn held(path: &Path) -> bool {
    PICKED.with(|p| p.borrow().contains_key(path))
}

/// How large the file kept under `path` is, without taking it.
pub(crate) fn held_len(path: &Path) -> Option<usize> {
    PICKED.with(|p| p.borrow().get(path).map(Vec::len))
}

/// Above this, opening a file in a tab is said to be risky before it is read into the
/// model: a browser tab has far less memory than the desktop, and an IFC file peaks at
/// many times its size while it is read. It is a warning in the status, not a refusal:
/// the file is still opened, as the user asked.
pub(crate) const BIG_FILE: usize = 64 << 20;

/// Download `bytes` as the file `name`: the browser asks where it goes (on an iPad, the
/// Files app / iCloud), as a save dialog does on the desktop.
pub(crate) fn download(name: &str, bytes: &[u8]) -> Result<(), String> {
    let window = web_sys::window().ok_or("no browser window")?;
    let document = window.document().ok_or("no browser document")?;
    let parts = js_sys::Array::new();
    parts.push(&js_sys::Uint8Array::from(bytes));
    let mut options = web_sys::BlobPropertyBag::new();
    options.set_type(mime(name));
    let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &options)
        .map_err(|e| format!("the browser refused the download: {e:?}"))?;
    let url = web_sys::Url::create_object_url_with_blob(&blob).map_err(|e| format!("the browser refused the download: {e:?}"))?;
    let anchor = document
        .create_element("a")
        .map_err(|e| format!("the browser refused the download: {e:?}"))?
        .dyn_into::<web_sys::HtmlAnchorElement>()
        .map_err(|_| "the browser refused the download".to_string())?;
    anchor.set_href(&url);
    anchor.set_download(name);
    anchor.click();
    // Revoking at once can cancel the download on Safari: let it go a little later.
    let revoke = Closure::once_into_js(move || {
        let _ = web_sys::Url::revoke_object_url(&url);
    });
    let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(revoke.unchecked_ref(), 60_000);
    Ok(())
}

fn mime(name: &str) -> &'static str {
    match Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "svg" => "image/svg+xml",
        "csv" => "text/csv",
        "json" | "bimc" | "bimt" | "bimf" => "application/json",
        "ifc" => "application/x-step",
        _ => "application/octet-stream",
    }
}

#[wasm_bindgen]
extern "C" {
    /// The page's IndexedDB bridge (`index.html`): one slot, the project being worked on.
    #[wasm_bindgen(js_namespace = bimcraftStore, js_name = get)]
    fn store_get() -> js_sys::Promise;
    #[wasm_bindgen(js_namespace = bimcraftStore, js_name = put)]
    fn store_put(value: &JsValue) -> js_sys::Promise;
    #[wasm_bindgen(js_namespace = bimcraftStore, js_name = clear)]
    fn store_clear() -> js_sys::Promise;
}

/// The project kept in the browser, if there is one: its file name and its bytes
/// (the project's JSON, as a `.bimc` holds it uncompressed).
pub async fn stored_project() -> Option<(String, Vec<u8>)> {
    let value = wasm_bindgen_futures::JsFuture::from(store_get()).await.ok()?;
    if value.is_null() || value.is_undefined() {
        return None;
    }
    let name = js_sys::Reflect::get(&value, &"name".into()).ok()?.as_string()?;
    let bytes = js_sys::Reflect::get(&value, &"bytes".into()).ok()?;
    let bytes = js_sys::Uint8Array::new(&bytes).to_vec();
    (!bytes.is_empty()).then_some((name, bytes))
}

/// Keep the project in the browser, replacing the one kept before. Fire and forget:
/// a refusal (private browsing, quota) only means the next start is the sample again.
fn store_project(name: &str, bytes: &[u8]) {
    let value = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&value, &"name".into(), &name.into());
    let _ = js_sys::Reflect::set(&value, &"bytes".into(), &js_sys::Uint8Array::from(bytes));
    wasm_bindgen_futures::spawn_local(async move {
        let _ = wasm_bindgen_futures::JsFuture::from(store_put(&value)).await;
    });
}

/// Forget the project kept in the browser (the address asked for a fresh start).
pub fn forget_stored_project() {
    wasm_bindgen_futures::spawn_local(async {
        let _ = wasm_bindgen_futures::JsFuture::from(store_clear()).await;
    });
}

/// What was last kept, and when the model last changed: the autosave writes a few
/// seconds after a change, not on every frame of a drag.
struct Autosave {
    kept: Option<usize>,
    changed: Option<(usize, Instant)>,
}

thread_local! {
    static AUTOSAVE: RefCell<Autosave> = const { RefCell::new(Autosave { kept: None, changed: None }) };
}

/// Keep the active project in the browser once it has settled: called every frame,
/// writes at most once per change, a few seconds after it. The sample house untouched
/// is not kept (a fresh start is the sample anyway); a project opened or edited is.
pub(crate) fn maybe_autosave(session: &Session) {
    let model: &Arc<Model> = &session.model;
    let id = Arc::as_ptr(model) as usize;
    let due = AUTOSAVE.with(|a| {
        let mut a = a.borrow_mut();
        if a.kept == Some(id) {
            a.changed = None;
            return false;
        }
        match a.changed {
            Some((changed, at)) if changed == id => {
                if at.elapsed() >= std::time::Duration::from_secs(3) {
                    a.kept = Some(id);
                    a.changed = None;
                    true
                } else {
                    false
                }
            }
            _ => {
                a.changed = Some((id, Instant::now()));
                false
            }
        }
    });
    if !due {
        return;
    }
    // Nothing done to the sample yet: there is nothing to restore that a start wouldn't.
    if session.path.is_none() && !session.dirty() {
        return;
    }
    let name = session
        .path
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| bimcraft_core::files::file_name(&model.name, bimcraft_core::files::PROJECT));
    if let Ok(text) = model.to_json() {
        store_project(&name, text.as_bytes());
    }
}
