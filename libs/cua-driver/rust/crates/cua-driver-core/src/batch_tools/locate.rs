// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Find windows and elements by description, wait for them, and check them.
//!
//! Used by `run_steps` steps that name their target (`role`, `name`, `app`,
//! `window`) instead of carrying a token from an earlier read, and by the
//! per-step `wait_for` / `expect` checks. Every read goes through the same
//! [`ToolRegistry`] entry point a direct call uses (`list_windows`,
//! `list_apps`, `get_window_state`), so a lookup is held to the same session,
//! policy and approval checks as the reads a model would make itself.
//!
//! Lookup reads ask for `full_output`, which the `since` snapshot memory does
//! not remember, so they never become the baseline of the caller's next
//! `since:"latest"` diff.

use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::{
    protocol::{Content, ToolResult},
    tool::ToolRegistry,
};

/// Keys a step may add to an action's arguments to name its target. They are
/// removed before the action tool runs.
pub(crate) const SELECTOR_KEYS: &[&str] =
    &["role", "name", "label", "exact", "nth", "app", "window"];
/// Keys a `wait_for` / `expect` check accepts.
pub(crate) const CHECK_KEYS: &[&str] = &[
    "role",
    "name",
    "label",
    "exact",
    "text",
    "nth",
    "app",
    "window",
    "pid",
    "window_id",
    "gone",
    "value",
    "value_contains",
    "enabled",
    "selected",
    "timeout_ms",
];

/// Default wait for a named target to appear before its action runs.
pub(crate) const DEFAULT_FIND_TIMEOUT_MS: u64 = 3_000;
/// Default wait for a `wait_for` check.
pub(crate) const DEFAULT_WAIT_TIMEOUT_MS: u64 = 5_000;
/// Default wait for an `expect` check.
pub(crate) const DEFAULT_EXPECT_TIMEOUT_MS: u64 = 2_000;
/// Longest wait any single check may ask for.
pub(crate) const MAX_CHECK_TIMEOUT_MS: u64 = 10_000;
use crate::expectation::STATE_POLL_INTERVAL as POLL_INTERVAL;
/// Pauses after the first misses of a wait, before it settles on
/// [`POLL_INTERVAL`]. A control that appears just after the first read is
/// then seen within tens of milliseconds instead of a full interval later.
const EARLY_RETRY_PAUSES: [Duration; 3] = [
    Duration::from_millis(15),
    Duration::from_millis(30),
    Duration::from_millis(60),
];
const CANDIDATES_SHOWN: usize = 5;
/// Most windows of one app a lookup reads per poll.
const MAX_WINDOWS_SEARCHED: usize = 4;

/// Which window a step or check addresses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WindowSpec {
    pub pid: Option<i64>,
    pub window_id: Option<u64>,
    /// App name (case-insensitive, exact or substring) or bundle id.
    pub app: Option<String>,
    /// Case-insensitive substring of the window title.
    pub title: Option<String>,
}

impl WindowSpec {
    pub fn is_empty(&self) -> bool {
        self.pid.is_none() && self.window_id.is_none() && self.app.is_none() && self.title.is_none()
    }

    /// A spec that names one exact window needs no lookup.
    fn exact(&self) -> Option<(i64, u64)> {
        match (self.pid, self.window_id, &self.app, &self.title) {
            (Some(pid), Some(window_id), None, None) => Some((pid, window_id)),
            _ => None,
        }
    }

    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(app) = &self.app {
            parts.push(format!("app \"{app}\""));
        }
        if let Some(title) = &self.title {
            parts.push(format!("window \"{title}\""));
        }
        if let Some(pid) = self.pid {
            parts.push(format!("pid {pid}"));
        }
        if let Some(window_id) = self.window_id {
            parts.push(format!("window_id {window_id}"));
        }
        if parts.is_empty() {
            "no window".to_owned()
        } else {
            parts.join(", ")
        }
    }
}

/// Which element inside the window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ElementSpec {
    pub role: Option<String>,
    pub name: Option<String>,
    /// The name must be the element's whole label (case-insensitive), not
    /// the start of a word in it: "Delete" never matches "Delete all".
    pub exact: bool,
    /// Any row of the tree containing this text, display-only rows included.
    pub text: Option<String>,
    pub nth: Option<usize>,
    /// The tool that will act on the element, when known. Breaks a tie
    /// between same-named rows: set_value means the field, not its label.
    pub action: Option<&'static str>,
}

impl ElementSpec {
    pub fn is_empty(&self) -> bool {
        self.role.is_none() && self.name.is_none() && self.text.is_none()
    }

    pub fn describe(&self) -> String {
        let mut out = String::new();
        if let Some(role) = &self.role {
            out.push_str(role);
        } else {
            out.push_str("element");
        }
        if let Some(name) = &self.name {
            out.push_str(&format!(" \"{name}\""));
            if self.exact {
                out.push_str(" (exact)");
            }
        }
        if let Some(text) = &self.text {
            out.push_str(&format!(" with text \"{text}\""));
        }
        if let Some(nth) = self.nth {
            out.push_str(&format!(" (nth {nth})"));
        }
        out
    }
}

/// A `wait_for` or `expect` predicate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Check {
    pub window: WindowSpec,
    pub element: ElementSpec,
    pub gone: bool,
    pub value: Option<String>,
    pub value_contains: Option<String>,
    pub enabled: Option<bool>,
    pub selected: Option<bool>,
    pub timeout: Duration,
}

impl Check {
    pub fn parse(raw: &Value, default_timeout_ms: u64) -> Result<Self, String> {
        let object = raw
            .as_object()
            .ok_or("must be an object such as {\"role\":\"button\",\"name\":\"Save\"}")?;
        if let Some(key) = object
            .keys()
            .find(|key| !CHECK_KEYS.contains(&key.as_str()))
        {
            return Err(format!(
                "unknown field `{key}`; a check takes {}",
                CHECK_KEYS.join(", ")
            ));
        }
        let element = element_spec(object)?;
        if element.is_empty() {
            return Err("needs `role`, `name` or `text` to say which element".to_owned());
        }
        let window = window_spec(object)?;
        let gone = opt_bool(object, "gone")?.unwrap_or(false);
        let value = opt_string(object, "value")?;
        let value_contains = opt_string(object, "value_contains")?;
        let enabled = opt_bool(object, "enabled")?;
        let selected = opt_bool(object, "selected")?;
        if gone
            && (value.is_some()
                || value_contains.is_some()
                || enabled.is_some()
                || selected.is_some())
        {
            return Err("`gone:true` cannot be combined with value/enabled/selected".to_owned());
        }
        if element.text.is_some()
            && element.role.is_none()
            && element.name.is_none()
            && (value.is_some()
                || value_contains.is_some()
                || enabled.is_some()
                || selected.is_some())
        {
            return Err(
                "value/enabled/selected need `role` or `name`; `text` alone only checks that the text is shown"
                    .to_owned(),
            );
        }
        let timeout_ms = match object.get("timeout_ms") {
            None | Some(Value::Null) => default_timeout_ms,
            Some(value) => value
                .as_u64()
                .filter(|ms| *ms <= MAX_CHECK_TIMEOUT_MS)
                .ok_or_else(|| {
                    format!("`timeout_ms` must be an integer 0 to {MAX_CHECK_TIMEOUT_MS}")
                })?,
        };
        Ok(Self {
            window,
            element,
            gone,
            value,
            value_contains,
            enabled,
            selected,
            timeout: Duration::from_millis(timeout_ms),
        })
    }

    pub fn describe(&self) -> String {
        let mut out = self.element.describe();
        if self.gone {
            out.push_str(" is gone");
        } else {
            out.push_str(" is shown");
        }
        if let Some(value) = &self.value {
            out.push_str(&format!(", value \"{value}\""));
        }
        if let Some(value) = &self.value_contains {
            out.push_str(&format!(", value contains \"{value}\""));
        }
        if let Some(enabled) = self.enabled {
            out.push_str(if enabled { ", enabled" } else { ", disabled" });
        }
        if let Some(selected) = self.selected {
            out.push_str(if selected {
                ", selected"
            } else {
                ", not selected"
            });
        }
        out
    }
}

/// Split the selector keys out of an action's arguments.
pub(crate) fn take_selector(
    args: &mut Map<String, Value>,
) -> Result<(WindowSpec, ElementSpec), String> {
    let mut picked = Map::new();
    for key in SELECTOR_KEYS {
        if let Some(value) = args.remove(*key) {
            picked.insert((*key).to_owned(), value);
        }
    }
    let element = element_spec(&picked)?;
    if element.text.is_some() {
        return Err(
            "`text` only works in wait_for/expect; target an element by role and name".to_owned(),
        );
    }
    let mut window = window_spec(&picked)?;
    // A malformed pid/window_id is left to the tool's schema check, which
    // names the field the same way a direct call would.
    window.pid = args.get("pid").and_then(Value::as_i64);
    window.window_id = args.get("window_id").and_then(Value::as_u64);
    Ok((window, element))
}

fn element_spec(object: &Map<String, Value>) -> Result<ElementSpec, String> {
    let name = match (opt_string(object, "name")?, opt_string(object, "label")?) {
        (Some(_), Some(_)) => return Err("give `name` or `label`, not both".to_owned()),
        (name, label) => name.or(label),
    };
    let nth = match object.get("nth") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .ok_or("`nth` must be a non-negative integer (0 is the first match)")?
                as usize,
        ),
    };
    Ok(ElementSpec {
        role: opt_string(object, "role")?,
        name,
        exact: opt_bool(object, "exact")?.unwrap_or(false),
        text: opt_string(object, "text")?,
        nth,
        action: None,
    })
}

fn window_spec(object: &Map<String, Value>) -> Result<WindowSpec, String> {
    Ok(WindowSpec {
        pid: opt_i64(object, "pid")?,
        window_id: opt_u64(object, "window_id")?,
        app: opt_string(object, "app")?,
        title: opt_string(object, "window")?,
    })
}

fn opt_string(object: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.trim().to_owned())),
        Some(_) => Err(format!("`{key}` must be a non-empty string")),
    }
}

fn opt_bool(object: &Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(format!("`{key}` must be true or false")),
    }
}

fn opt_i64(object: &Map<String, Value>, key: &str) -> Result<Option<i64>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be an integer")),
    }
}

fn opt_u64(object: &Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be a non-negative integer")),
    }
}

/// One concrete window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Window {
    pub pid: i64,
    pub window_id: u64,
    pub app: Option<String>,
    pub title: Option<String>,
    pub on_screen: bool,
}

impl Window {
    pub fn describe(&self) -> String {
        let mut out = String::new();
        if let Some(app) = &self.app {
            out.push_str(app);
            out.push(' ');
        }
        out.push_str(&format!("window {}", self.window_id));
        if let Some(title) = self.title.as_deref().filter(|title| !title.is_empty()) {
            out.push_str(&format!(" \"{}\"", clip(title, 60)));
        }
        out
    }

    pub fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "window_id": self.window_id,
            "app": self.app,
            "title": self.title,
        })
    }
}

/// One accessibility read of a window.
#[derive(Clone, Debug)]
pub(crate) struct Read {
    pub window: Window,
    pub elements: Vec<Value>,
    pub markdown: String,
    /// The read stopped before the whole tree (its node or time budget ran
    /// out): an element of the role named may lie past the cut, so no other
    /// role stands in for it.
    pub truncated: bool,
    /// The read walked the items inside the menu bar's menus, not only its
    /// top-level titles (see [`reads_menu_bar`]).
    pub menus: bool,
}

/// An element found by description.
#[derive(Clone, Debug)]
pub(crate) struct Found {
    pub window: Window,
    pub element: Value,
    /// Set when no element had the role asked for and the one element of a
    /// role pressed alike, by that exact name, was used instead: says so,
    /// so the caller names it right next time.
    pub role_note: Option<String>,
    /// For a stand-in: a digest of the read, so a poll takes it only once
    /// the window has stopped changing (see [`Settle`]), and the miss the
    /// lookup would have reported without it, for a window that never did.
    pub digest: u64,
    pub fallback: Option<Miss>,
}

impl Found {
    pub fn token(&self) -> Option<&str> {
        self.element.get("element_token").and_then(Value::as_str)
    }

    pub fn describe(&self) -> String {
        describe_element(&self.element)
    }

    /// When an element of another role stood in for the role named: its own
    /// role and label, so a caller can say what was used without parsing
    /// the note.
    pub fn stand_in(&self) -> Option<Value> {
        self.role_note.as_ref()?;
        Some(json!({
            "role": self.element.get("role").and_then(Value::as_str).unwrap_or_default(),
            "name": label_of(&self.element),
        }))
    }
}

/// Why a lookup or check did not succeed.
#[derive(Clone, Debug)]
pub(crate) struct Miss {
    /// Stable machine-readable reason.
    pub code: &'static str,
    pub message: String,
    pub window: Option<Window>,
    /// For an `ambiguous`: a digest of the read, so a poll fails it only once
    /// the window has stopped changing. A list still filtering may narrow to
    /// one, and the role named may yet appear.
    pub settle_digest: Option<u64>,
    /// The name is on several elements of a role pressed alike and on none
    /// of the role named, so the role named may be in another window. A tie
    /// of the role named is that window's answer.
    pub other_roles: bool,
}

impl Miss {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            window: None,
            settle_digest: None,
            other_roles: false,
        }
    }

    /// Whether polling again can change the answer. A refused or failed
    /// read, or an ambiguous match, will not fix itself, and retrying a
    /// refused read would only repeat the refusal.
    fn worth_waiting(&self) -> bool {
        // Several elements of a role pressed alike: the role named may yet
        // appear, until the window settles.
        (self.code == "ambiguous" && self.settle_digest.is_some())
            || matches!(
                self.code,
                "not_found"
                    | "app_not_found"
                    | "window_not_found"
                    | "still_present"
                    | "unexpected_state"
            )
    }

    fn in_window(mut self, window: &Window) -> Self {
        self.window = Some(window.clone());
        self
    }
}

/// Outcome of a satisfied check.
#[derive(Clone, Debug)]
pub(crate) struct Checked {
    pub window: Option<Window>,
    pub observed: Option<String>,
    pub waited: Duration,
    /// As [`Found::role_note`]: the check held on an element of a role
    /// pressed alike, not the role named.
    pub role_note: Option<String>,
    /// As [`Found::digest`] and [`Found::fallback`].
    pub digest: u64,
    pub fallback: Option<Miss>,
    /// The read a presence check held on, so the step's lookup of the same
    /// element can pick it from that read instead of reading again.
    pub read: Option<Read>,
}

/// How long a window must read the same, showing the name asked for only on
/// elements of a role pressed alike, before a lookup uses the one such
/// element (or fails naming several). A page that is still loading (or a
/// dialog an earlier step opened) keeps changing, and may yet show the role
/// named.
const OTHER_ROLE_SETTLE: Duration = Duration::from_millis(1_500);

/// Tracks consecutive polls that show the name only on a role pressed alike,
/// in a window whose read stays the same.
#[derive(Default)]
struct Settle {
    since: Option<(Instant, u64)>,
}

impl Settle {
    /// `digest` is the read's, for a poll that showed the name only on a role
    /// pressed alike, or None for any other result.
    fn settled(&mut self, digest: Option<u64>) -> bool {
        let Some(digest) = digest else {
            self.since = None;
            return false;
        };
        match self.since {
            Some((at, seen)) if seen == digest => at.elapsed() >= OTHER_ROLE_SETTLE,
            _ => {
                self.since = Some((Instant::now(), digest));
                false
            }
        }
    }
}

/// Window and element lookup through the registry.
pub(crate) struct Locator<'a> {
    registry: &'a ToolRegistry,
    session: Option<String>,
    /// Hard stop for every poll loop (the batch's own time budget).
    deadline: Instant,
    /// When the batch ends with a default `observe`, the `max_elements` of
    /// that read: the first lookup of each window also makes one plain
    /// read with that budget, which `since:"latest"` remembers, so the end
    /// observation is a diff of what the batch changed rather than a full
    /// read of a window the caller never read.
    baseline_max_elements: Option<u64>,
    baselined: std::sync::Mutex<std::collections::HashSet<(i64, u64)>>,
}

impl<'a> Locator<'a> {
    pub fn new(registry: &'a ToolRegistry, session: Option<String>, deadline: Instant) -> Self {
        Self {
            registry,
            session,
            deadline,
            baseline_max_elements: None,
            baselined: Default::default(),
        }
    }

    pub fn with_observe_baseline(mut self, max_elements: u64) -> Self {
        self.baseline_max_elements = Some(max_elements);
        self
    }

    fn with_session(&self, mut args: Value) -> Value {
        if let (Some(session), Some(object)) = (&self.session, args.as_object_mut()) {
            object.insert("session".to_owned(), Value::String(session.clone()));
        }
        args
    }

    async fn call(&self, tool: &str, args: Value) -> Result<Value, String> {
        let result = self.registry.invoke(tool, self.with_session(args)).await;
        if result.is_error == Some(true) {
            return Err(format!("{tool}: {}", first_text(&result)));
        }
        Ok(result.structured_content.unwrap_or(Value::Null))
    }

    /// Resolve a spec to one window. With only `app` or `pid`, the app's
    /// frontmost window wins, so a dialog that opens on top is found.
    pub async fn window(&self, spec: &WindowSpec) -> Result<Window, Miss> {
        if let Some((pid, window_id)) = spec.exact() {
            return Ok(Window {
                pid,
                window_id,
                app: None,
                title: None,
                on_screen: true,
            });
        }
        self.listed_window(spec).await
    }

    /// Like [`Self::window`], but always confirms the window through
    /// `list_windows`, so the result carries its app name and title.
    pub async fn listed_window(&self, spec: &WindowSpec) -> Result<Window, Miss> {
        let mut windows = self.listed_windows(spec).await?;
        Ok(windows.remove(0))
    }

    /// Every window matching `spec`, best first: on-screen before
    /// off-screen, then topmost (largest z_index) first. Never empty.
    pub async fn listed_windows(&self, spec: &WindowSpec) -> Result<Vec<Window>, Miss> {
        if spec.is_empty() {
            return Err(Miss::new(
                "no_window",
                "no window to look in: give `app` (or pid and window_id) on this step or an earlier one",
            ));
        }
        let mut list_args = json!({"on_screen_only": false});
        if let Some(pid) = spec.pid {
            list_args["pid"] = json!(pid);
        }
        let listed = self
            .call("list_windows", list_args)
            .await
            .map_err(|error| Miss::new("lookup_failed", error))?;
        let windows: Vec<Value> = listed
            .get("windows")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut candidates: Vec<&Value> = windows
            .iter()
            .filter(|window| window.get("pid").and_then(Value::as_i64).is_some())
            .collect();
        if let Some(app) = &spec.app {
            let by_name: Vec<&Value> = candidates
                .iter()
                .copied()
                .filter(|window| text_matches(window.get("app_name"), app))
                .collect();
            candidates = if by_name.is_empty() {
                let pids = self.app_pids(app).await;
                candidates
                    .into_iter()
                    .filter(|window| {
                        window
                            .get("pid")
                            .and_then(Value::as_i64)
                            .is_some_and(|pid| pids.contains(&pid))
                    })
                    .collect()
            } else {
                by_name
            };
            if candidates.is_empty() {
                let mut apps: Vec<&str> = windows
                    .iter()
                    .filter_map(|window| window.get("app_name").and_then(Value::as_str))
                    .collect();
                apps.sort_unstable();
                apps.dedup();
                return Err(Miss::new(
                    "app_not_found",
                    format!(
                        "no window of app \"{app}\" (apps with windows: {})",
                        if apps.is_empty() {
                            "none".to_owned()
                        } else {
                            apps.join(", ")
                        }
                    ),
                ));
            }
        }
        if let Some(window_id) = spec.window_id {
            candidates.retain(|window| {
                window.get("window_id").and_then(Value::as_u64) == Some(window_id)
            });
        }
        if let Some(title) = &spec.title {
            let before: Vec<String> = candidates
                .iter()
                .filter_map(|window| window.get("title").and_then(Value::as_str))
                .map(|title| format!("\"{}\"", clip(title, 40)))
                .collect();
            candidates.retain(|window| text_matches(window.get("title"), title));
            if candidates.is_empty() {
                return Err(Miss::new(
                    "window_not_found",
                    format!(
                        "no window titled like \"{title}\" for {} (titles: {})",
                        spec.describe(),
                        if before.is_empty() {
                            "none".to_owned()
                        } else {
                            before.join(", ")
                        }
                    ),
                ));
            }
        }
        if candidates.is_empty() {
            return Err(Miss::new(
                "window_not_found",
                format!("no window for {}", spec.describe()),
            ));
        }
        // On-screen windows first, then the topmost (largest z_index).
        let mut ranked: Vec<(usize, &Value)> = candidates.into_iter().enumerate().collect();
        ranked.sort_by_key(|(order, window)| {
            let on_screen = window.get("is_on_screen").and_then(Value::as_bool) != Some(false);
            let z = window
                .get("z_index")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MIN);
            std::cmp::Reverse((on_screen, z, std::cmp::Reverse(*order)))
        });
        Ok(ranked
            .into_iter()
            .map(|(_, window)| Window {
                pid: window
                    .get("pid")
                    .and_then(Value::as_i64)
                    .unwrap_or_default(),
                window_id: window
                    .get("window_id")
                    .and_then(Value::as_u64)
                    .unwrap_or_default(),
                app: window
                    .get("app_name")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                title: window
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                on_screen: window.get("is_on_screen").and_then(Value::as_bool) != Some(false),
            })
            .collect())
    }

    /// The windows a lookup searches, best first. An exact pid/window_id is
    /// the only one; otherwise the app's on-screen windows in stacking
    /// order, so an element in a dialog on top is found first and one in
    /// the main window is still found when a transient popup is on top.
    pub async fn search_windows(&self, spec: &WindowSpec) -> Result<Vec<Window>, Miss> {
        if spec.exact().is_some() {
            return Ok(vec![self.window(spec).await?]);
        }
        let windows = self.listed_windows(spec).await?;
        let on_screen: Vec<Window> = windows.iter().filter(|w| w.on_screen).cloned().collect();
        let mut pool = if on_screen.is_empty() {
            windows
        } else {
            on_screen
        };
        pool.truncate(MAX_WINDOWS_SEARCHED);
        Ok(pool)
    }

    /// Pids of running apps whose name or bundle id matches.
    async fn app_pids(&self, app: &str) -> Vec<i64> {
        let Ok(listed) = self.call("list_apps", json!({})).await else {
            return Vec::new();
        };
        listed
            .get("apps")
            .and_then(Value::as_array)
            .map(|apps| {
                apps.iter()
                    .filter(|entry| {
                        entry
                            .get("bundle_id")
                            .and_then(Value::as_str)
                            .is_some_and(|bundle| bundle.eq_ignore_ascii_case(app))
                            || text_matches(entry.get("name"), app)
                    })
                    .filter_map(|entry| entry.get("pid").and_then(Value::as_i64))
                    .filter(|pid| *pid > 0)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// One fresh accessibility read. It refreshes the window's element
    /// tokens, so the tokens it returns are the ones to act with.
    ///
    /// With `menus` false the menu bar shows only its top-level titles: on
    /// macOS walking every menu of an app's menu bar is most of a read's
    /// time, and a lookup of anything but a menu item never needs them.
    pub async fn read(&self, window: &Window, menus: bool) -> Result<Read, Miss> {
        if let Some(max_elements) = self.baseline_max_elements {
            let first = self
                .baselined
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((window.pid, window.window_id));
            if first {
                // Best effort: a failed baseline only means a full end read.
                let _ = self
                    .call(
                        "get_window_state",
                        json!({
                            "pid": window.pid,
                            "window_id": window.window_id,
                            "max_elements": max_elements,
                            "include_screenshot": false,
                        }),
                    )
                    .await;
            }
        }
        let call = self.call(
            "get_window_state",
            json!({
                "pid": window.pid,
                "window_id": window.window_id,
                "full_output": true,
                "include_screenshot": false,
            }),
        );
        let mut state = if menus {
            call.await
        } else {
            crate::window_state_view::with_menu_bar_collapsed(call).await
        }
        .map_err(|error| Miss::new("read_failed", error).in_window(window))?;
        // Full trees can contain thousands of rows. Move the two fields
        // the locator consumes instead of cloning the entire projection.
        let elements = match state.get_mut("elements").map(Value::take) {
            Some(Value::Array(rows)) => rows,
            _ => Vec::new(),
        };
        let markdown = match state.get_mut("tree_markdown").map(Value::take) {
            Some(Value::String(text)) => text,
            _ => String::new(),
        };
        Ok(Read {
            window: window.clone(),
            elements,
            markdown,
            truncated: state.get("truncated").and_then(Value::as_bool) == Some(true),
            menus,
        })
    }

    /// Find exactly one element, waiting up to `timeout` for it to appear.
    pub async fn find(
        &self,
        window: &WindowSpec,
        element: &ElementSpec,
        timeout: Duration,
    ) -> Result<Found, Miss> {
        self.find_settled(window, element, timeout, false).await
    }

    /// As [`Locator::find`]. A stand-in of another role is used once the
    /// window has settled, or at once when `settled` (a check just held on
    /// it after the window settled). A window that never settles fails as
    /// it would without the stand-in.
    pub async fn find_settled(
        &self,
        window: &WindowSpec,
        element: &ElementSpec,
        timeout: Duration,
        settled: bool,
    ) -> Result<Found, Miss> {
        let started = Instant::now();
        let deadline = (started + timeout).min(self.deadline);
        let mut settle = Settle::default();
        let waited = |mut miss: Miss| {
            let waited = started.elapsed().as_millis();
            if waited > 0 {
                miss.message = format!("{} (waited {waited} ms)", miss.message);
            }
            miss
        };
        let mut misses = 0;
        loop {
            let before = crate::desktop_state::desktop().snapshot();
            let read_started = Instant::now();
            let attempt = self.find_once(window, element).await;
            match attempt {
                Ok(found) if found.role_note.is_none() => return Ok(found),
                Ok(found) => {
                    if settled || settle.settled(Some(found.digest)) {
                        return Ok(found);
                    }
                    if Instant::now() + POLL_INTERVAL > deadline {
                        return Err(waited(found.fallback.expect("a stand-in keeps its miss")));
                    }
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
                Err(miss) if !miss.worth_waiting() => return Err(miss),
                Err(miss) => {
                    let now = Instant::now();
                    let pause = if settle.settled(miss.settle_digest) {
                        None
                    } else {
                        next_pause(
                            misses,
                            now - read_started,
                            deadline.saturating_duration_since(now),
                        )
                    };
                    let Some(pause) = pause else {
                        return Err(waited(miss));
                    };
                    misses += 1;
                    crate::desktop_state::desktop()
                        .changed_since(before, pause)
                        .await;
                }
            }
        }
    }

    /// One pass over the windows `spec` names: the first window holding a
    /// unique match wins. When none does, the miss comes from the window
    /// with the most elements, whose nearest matches are the useful ones.
    async fn find_once(&self, spec: &WindowSpec, element: &ElementSpec) -> Result<Found, Miss> {
        let windows = self.search_windows(spec).await?;
        let mut best_miss: Option<(usize, Miss)> = None;
        // Another role pressed alike only stands in when no window shows
        // the role named.
        let mut stand_in: Option<Found> = None;
        for window in &windows {
            let read = self.read(window, reads_menu_bar(element)).await?;
            match pick(&read, element) {
                Ok(found) if found.role_note.is_none() => return Ok(found),
                Ok(found) => {
                    stand_in.get_or_insert(found);
                }
                Err(miss) if miss.code == "ambiguous" || miss.code == "not_addressable" => {
                    // Several of a role pressed alike: the role named may be
                    // in another window.
                    if miss.other_roles {
                        let size = read.elements.len();
                        if best_miss.as_ref().is_none_or(|(best, _)| size > *best) {
                            best_miss = Some((size, miss.in_window(window)));
                        }
                        continue;
                    }
                    return Err(miss.in_window(window));
                }
                Err(miss) => {
                    let size = read.elements.len();
                    if best_miss.as_ref().is_none_or(|(best, _)| size > *best) {
                        best_miss = Some((size, miss.in_window(window)));
                    }
                }
            }
        }
        if let Some(found) = stand_in {
            return Ok(found);
        }
        let (size, mut miss) = best_miss.expect("search_windows is never empty");
        if size == 0 {
            if let Some(closed) = self.closed_window(spec, &windows[0]).await {
                return Err(closed);
            }
        }
        if windows.len() > 1 {
            miss.message = format!(
                "{} (searched {} windows of the app)",
                miss.message,
                windows.len()
            );
        }
        Err(miss)
    }

    /// For a window named exactly by pid and window id that read no
    /// elements: a miss when it is closed or off screen, since no element
    /// will appear in it however long a step waits. A window that is still
    /// shown may just be loading, and is waited for.
    async fn closed_window(&self, spec: &WindowSpec, window: &Window) -> Option<Miss> {
        spec.exact()?;
        match self.listed_windows(spec).await {
            Ok(windows) if windows.first().is_some_and(|listed| listed.on_screen) => None,
            Err(miss) if miss.code != "window_not_found" => None,
            Ok(_) | Err(_) => Some(
                Miss::new(
                    "window_not_on_screen",
                    format!(
                        "window {} is closed or not on screen, so nothing in it can be found",
                        window.window_id
                    ),
                )
                .in_window(window),
            ),
        }
    }

    /// One pass of a check over the windows it names. A presence check
    /// holds when any window satisfies it; `gone` holds when none shows it.
    async fn check_once(
        &self,
        check: &Check,
        spec: &WindowSpec,
        started: Instant,
    ) -> Result<Checked, Miss> {
        let windows = match self.search_windows(spec).await {
            Ok(windows) => windows,
            Err(miss)
                if check.gone && matches!(miss.code, "window_not_found" | "app_not_found") =>
            {
                return Ok(Checked {
                    window: None,
                    observed: Some(format!("{} is closed", spec.describe())),
                    waited: started.elapsed(),
                    role_note: None,
                    digest: 0,
                    fallback: None,
                    read: None,
                })
            }
            Err(miss) => return Err(miss),
        };
        let mut best_miss: Option<(usize, Miss)> = None;
        // A hold on another role pressed alike only counts when no window
        // shows the role named.
        let mut stand_in: Option<Checked> = None;
        for window in &windows {
            let read = match self.read(window, reads_menu_bar(&check.element)).await {
                Ok(read) => read,
                // A window that closed between the lookup and the read has
                // no elements left.
                Err(_) if check.gone => continue,
                Err(miss) => return Err(miss),
            };
            match evaluate(check, &read) {
                Ok((observed, role_note)) if !check.gone => {
                    let checked = Checked {
                        window: Some(window.clone()),
                        observed,
                        waited: started.elapsed(),
                        fallback: role_note
                            .as_ref()
                            .and_then(|_| evaluate_as_named(check, &read).err()),
                        role_note,
                        digest: digest(&read),
                        read: None,
                    };
                    if checked.role_note.is_none() {
                        return Ok(Checked {
                            read: Some(read),
                            ..checked
                        });
                    }
                    stand_in.get_or_insert(checked);
                }
                Ok(_) => {}
                Err(miss) if check.gone => return Err(miss),
                Err(miss) => {
                    let size = read.elements.len();
                    if best_miss.as_ref().is_none_or(|(best, _)| size > *best) {
                        best_miss = Some((size, miss));
                    }
                }
            }
        }
        if let Some(checked) = stand_in {
            return Ok(checked);
        }
        match best_miss {
            None => Ok(Checked {
                window: windows.first().cloned(),
                observed: None,
                waited: started.elapsed(),
                role_note: None,
                digest: 0,
                fallback: None,
                read: None,
            }),
            Some((size, mut miss)) => {
                if size == 0 {
                    if let Some(closed) = self.closed_window(spec, &windows[0]).await {
                        return Err(closed);
                    }
                }
                if windows.len() > 1 {
                    miss.message = format!(
                        "{} (searched {} windows of the app)",
                        miss.message,
                        windows.len()
                    );
                }
                Err(miss)
            }
        }
    }

    /// Poll until the check holds or its timeout passes.
    pub async fn check(&self, check: &Check, fallback: &WindowSpec) -> Result<Checked, Miss> {
        let window_spec = if check.window.is_empty() {
            fallback.clone()
        } else {
            check.window.clone()
        };
        let started = Instant::now();
        let deadline = (started + check.timeout).min(self.deadline);
        let mut settle = Settle::default();
        let checked_for = |mut miss: Miss| {
            miss.message = format!(
                "{} (checked for {} ms)",
                miss.message,
                started.elapsed().as_millis()
            );
            miss
        };
        let mut misses = 0;
        loop {
            let before = crate::desktop_state::desktop().snapshot();
            let read_started = Instant::now();
            let outcome = self.check_once(check, &window_spec, started).await;
            match outcome {
                Ok(checked) if checked.role_note.is_none() => return Ok(checked),
                Ok(checked) => {
                    if settle.settled(Some(checked.digest)) {
                        return Ok(checked);
                    }
                    if Instant::now() + POLL_INTERVAL > deadline {
                        return Err(checked_for(
                            checked.fallback.expect("a stand-in keeps its miss"),
                        ));
                    }
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
                Err(miss) if !miss.worth_waiting() => return Err(miss),
                Err(miss) => {
                    let now = Instant::now();
                    let pause = if settle.settled(miss.settle_digest) {
                        None
                    } else {
                        next_pause(
                            misses,
                            now - read_started,
                            deadline.saturating_duration_since(now),
                        )
                    };
                    let Some(pause) = pause else {
                        return Err(checked_for(miss));
                    };
                    misses += 1;
                    crate::desktop_state::desktop()
                        .changed_since(before, pause)
                        .await;
                }
            }
        }
    }
}

/// How long a wait pauses after its `misses`-th miss before reading again,
/// or `None` when the next read could not finish before the deadline.
///
/// The first pauses come from [`EARLY_RETRY_PAUSES`], later ones are
/// [`POLL_INTERVAL`]. A pause is never shorter than the last read took (up to
/// [`POLL_INTERVAL`]), so a large tree is read no more often than at the
/// fixed cadence. The pause shrinks to fit the time left, so a short timeout
/// still reads again when one more read of that cost fits.
fn next_pause(misses: usize, last_read: Duration, remaining: Duration) -> Option<Duration> {
    let budget = remaining
        .checked_sub(last_read)
        .filter(|left| !left.is_zero())?;
    let pause = EARLY_RETRY_PAUSES
        .get(misses)
        .map_or(POLL_INTERVAL, |early| {
            (*early).max(last_read).min(POLL_INTERVAL)
        });
    Some(pause.min(budget))
}

/// Elements of a read that match `spec`. Exact name matches win over
/// substring matches; zero-size elements only count when nothing visible
/// matches.
pub(crate) fn matches<'r>(read: &'r Read, spec: &ElementSpec) -> Vec<&'r Value> {
    let by_role: Vec<&Value> = read
        .elements
        .iter()
        .filter(|element| element.get("display_only").and_then(Value::as_bool) != Some(true))
        .filter(|element| {
            spec.role.as_deref().is_none_or(|role| {
                element
                    .get("role")
                    .and_then(Value::as_str)
                    .is_some_and(|actual| role_matches(role, actual))
            })
        })
        .collect();
    let named: Vec<&Value> = match &spec.name {
        None => by_role,
        Some(name) => {
            let needle = fold(name);
            let exact: Vec<&Value> = by_role
                .iter()
                .copied()
                .filter(|element| label_of(element).is_some_and(|label| fold(label) == needle))
                .collect();
            if exact.is_empty() && !spec.exact {
                by_role
                    .into_iter()
                    .filter(|element| {
                        label_of(element).is_some_and(|label| has_word_start(&fold(label), &needle))
                    })
                    .collect()
            } else {
                exact
            }
        }
    };
    let visible: Vec<&Value> = named
        .iter()
        .copied()
        .filter(|element| has_area(element))
        .collect();
    // Copies are left out here, so `nth` and every candidate list count the
    // same elements.
    distinct(if visible.is_empty() { named } else { visible })
}

/// Lowercase role without the platform prefix: "AXTextField" -> "textfield".
fn bare_role(role: &str) -> String {
    let folded: String = role
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(|c| c.to_lowercase())
        .collect();
    folded
        .strip_prefix("ax")
        .map(str::to_owned)
        .unwrap_or(folded)
}

/// Narrow several matches to the ones the caller most plausibly meant: those
/// whose role is exactly the one named ("textfield" over a matching
/// AXTextArea), then, with no role named, those the acting tool can use (a
/// field for set_value rather than its label, a control for click rather
/// than static text). Returns the input unchanged when no rule narrows it.
fn narrow<'r>(found: Vec<&'r Value>, spec: &ElementSpec) -> Vec<&'r Value> {
    if found.len() < 2 || spec.nth.is_some() {
        return found;
    }
    let role_of = |element: &Value| {
        element
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let keep = |found: &Vec<&'r Value>, rule: &dyn Fn(&Value) -> bool| -> Option<Vec<&'r Value>> {
        let kept: Vec<&Value> = found.iter().copied().filter(|e| rule(e)).collect();
        (!kept.is_empty() && kept.len() < found.len()).then_some(kept)
    };
    let mut found = found;
    if let Some(role) = &spec.role {
        let wanted = bare_role(role);
        if let Some(kept) = keep(&found, &|e| bare_role(&role_of(e)) == wanted) {
            found = kept;
        }
    } else if let Some(action) = spec.action {
        let usable: &[&str] = match action {
            "set_value" | "type_text" => &["textfield", "popupbutton", "checkbox", "slider"],
            _ => &[],
        };
        let rule: Box<dyn Fn(&Value) -> bool> = if usable.is_empty() {
            Box::new(|e: &Value| {
                !matches!(
                    role_family(&role_of(e)).as_str(),
                    "statictext" | "image" | "group"
                )
            })
        } else {
            Box::new(move |e: &Value| usable.contains(&role_family(&role_of(e)).as_str()))
        };
        if let Some(kept) = keep(&found, &*rule) {
            found = kept;
        }
    }
    found
}

/// A spreadsheet address such as `A8` or `AB120`.
fn is_cell_address(name: &str) -> bool {
    let name = name.trim();
    let letters = name.chars().take_while(char::is_ascii_alphabetic).count();
    let digits = &name[letters..];
    (1..=3).contains(&letters)
        && !digits.is_empty()
        && digits.len() <= 7
        && digits.chars().all(|c| c.is_ascii_digit())
        && !digits.starts_with('0')
}

/// Grids (LibreOffice Calc, Numbers, Excel) expose only the cells on screen,
/// so a name that reads as a cell address and is missing is usually a cell
/// outside the view. Say how to reach it instead of leaving look-alikes.
fn spreadsheet_cell_hint(spec: &ElementSpec) -> String {
    match &spec.name {
        Some(name) if is_cell_address(name) => format!(
            ". If `{}` is a spreadsheet cell, only the visible cells are in the tree. Click the \
             Name Box (the combo box named after the current cell, for example \"A1\"), \
             type_text the address and a newline (\"{}\\n\"), then type_text the value and \
             press_key tab or return. A window with a dialog open (Tip of the Day, \
             Confirmation) refuses keys until that dialog is answered",
            name.trim(),
            name.trim()
        ),
        _ => String::new(),
    }
}

fn pick(read: &Read, spec: &ElementSpec) -> Result<Found, Miss> {
    pick_with(read, spec, true)
}

/// Whether a lookup of `spec` needs the items inside the menu bar's menus.
/// Only a menu item can be one; an element named without a role might be.
pub(crate) fn reads_menu_bar(spec: &ElementSpec) -> bool {
    match &spec.role {
        None => true,
        Some(role) => matches!(
            role_family(role).as_str(),
            "menuitem" | "menubaritem" | "menu" | "menubar"
        ),
    }
}

/// The element a step names, picked from the read its `wait_for` just held
/// on, when both address the same exact window and that read walked the
/// menus the lookup would. None means the step looks it up as usual.
///
/// The read is current: the check returned the moment it held, and the
/// tokens it carries are the window's latest.
pub(crate) fn pick_from_check(
    checked: &Checked,
    window: &WindowSpec,
    element: &ElementSpec,
) -> Option<Found> {
    if checked.role_note.is_some() {
        return None;
    }
    let read = checked.read.as_ref()?;
    if window.exact()? != (read.window.pid, read.window.window_id)
        || read.menus != reads_menu_bar(element)
    {
        return None;
    }
    pick(read, element)
        .ok()
        .filter(|found| found.role_note.is_none())
}

/// As [`pick`]; with `stand_in` false, no element of another role stands in.
fn pick_with(read: &Read, spec: &ElementSpec, stand_in: bool) -> Result<Found, Miss> {
    let found = narrow(matches(read, spec), spec);
    let mut role_note = None;
    let chosen = match (found.len(), spec.nth) {
        (0, _) => {
            // The tree may show the element as a row without an index: it
            // exposes no AX actions (a LibreOffice sheet tab, for one), so no
            // name lookup can act on it. Say so instead of offering
            // look-alikes, so the next call clicks it by pixel.
            if let Some(row) = display_rows(read, spec).first() {
                let text = row.get("text").and_then(Value::as_str).unwrap_or_default();
                return Err(Miss::new(
                    "not_addressable",
                    format!(
                        "{} is in {} as `{}` but has no element index (it exposes no \
                         accessibility actions), so it cannot be targeted by name or token. \
                         Click it by pixel x,y read from the window's screenshot; toolkits \
                         that ignore background clicks also need delivery_mode:\"foreground\". \
                         For a tab or sheet tab the app's own shortcut (press_key ctrl+pagedown \
                         for the next sheet) or invoke_menu works without a pixel click",
                        spec.describe(),
                        read.window.describe(),
                        clip(text, 80)
                    ),
                ));
            }
            match other_roles(read, spec).filter(|_| stand_in) {
                Some(alike) if alike.len() == 1 => {
                    role_note = Some(role_note_for(spec, alike[0]));
                    alike[0]
                }
                Some(alike) => {
                    return Err(several_alike(read, spec, &alike));
                }
                None => {
                    return Err(Miss::new(
                        "not_found",
                        format!(
                            "no {} in {}{}{}",
                            spec.describe(),
                            read.window.describe(),
                            near_misses(read, spec),
                            spreadsheet_cell_hint(spec)
                        ),
                    ));
                }
            }
        }
        (count, Some(nth)) if nth >= count => {
            return Err(Miss::new(
                "not_found",
                format!(
                    "nth {nth} asked but only {count} {} in {}",
                    spec.describe(),
                    read.window.describe()
                ),
            ))
        }
        (_, Some(nth)) => found[nth],
        (1, None) => found[0],
        (count, None) => {
            let listed: Vec<String> = found
                .iter()
                .take(CANDIDATES_SHOWN)
                .enumerate()
                .map(|(nth, element)| format!("nth {nth}: {}", describe_element(element)))
                .collect();
            // A list still filling or filtering (a search typed a moment ago)
            // may narrow to one: a poll waits for the window to settle first.
            let mut miss = Miss::new(
                "ambiguous",
                format!(
                    "{count} elements match {} in {}; add `nth` or a more exact name: {}",
                    spec.describe(),
                    read.window.describe(),
                    listed.join("; ")
                ),
            );
            miss.settle_digest = Some(digest(read));
            return Err(miss);
        }
    };
    if chosen
        .get("element_token")
        .and_then(Value::as_str)
        .is_none()
    {
        return Err(Miss::new(
            "not_addressable",
            format!(
                "{} in {} has no element_token to act on",
                describe_element(chosen),
                read.window.describe()
            ),
        ));
    }
    Ok(Found {
        window: read.window.clone(),
        element: chosen.clone(),
        fallback: role_note
            .as_ref()
            .and_then(|_| pick_with(read, spec, false).err()),
        role_note,
        digest: digest(read),
    })
}

/// A digest of what a read shows, without its per-read element tokens: two
/// reads with the same digest show the same elements in the same places.
fn digest(read: &Read) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for element in &read.elements {
        let mut element = element.clone();
        if let Some(fields) = element.as_object_mut() {
            fields.remove("element_token");
        }
        element.to_string().hash(&mut hasher);
    }
    read.markdown.hash(&mut hasher);
    hasher.finish()
}

/// Role families that are pressed alike. On a web page whether a control is
/// a button or a link is rarely visible, and models confuse the two; pressing
/// either does the same. Toggles, choices and menus keep their own roles, and
/// so does a toggle button (see [`toggles`]).
const PRESSED_ALIKE: &[&str] = &["button", "link"];

fn pressed_alike(role: &str) -> bool {
    PRESSED_ALIKE.contains(&role_family(role).as_str())
}

/// A toggle button, or anything with a pressed or checked state: pressing it
/// changes that state, so it never stands in for a button or link.
fn toggles(role: &str, element: Option<&Value>) -> bool {
    let normalized: String = role
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(|c| c.to_lowercase())
        .collect();
    if normalized.contains("toggle") {
        return true;
    }
    let Some(element) = element else {
        return false;
    };
    // Many web elements report AXSelected false, so only a set one counts.
    ["checked", "pressed"]
        .iter()
        .any(|field| element.get(field).is_some_and(|value| !value.is_null()))
        || element.get("selected").and_then(Value::as_bool) == Some(true)
        || element
            .get("value")
            .and_then(Value::as_str)
            .is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "0" | "1" | "true" | "false" | "on" | "off" | "mixed"
                )
            })
}

/// When nothing of the named role matches: the elements of a role pressed
/// alike that carry the exact name, if any. Only a button or link (never a
/// toggle) stands in for the other, only for a lookup that presses or checks
/// it, never for one that types into it or a pick by position, and never
/// from a truncated read, where the role named may lie past the cut.
fn other_roles<'r>(read: &'r Read, spec: &ElementSpec) -> Option<Vec<&'r Value>> {
    let (Some(role), Some(name)) = (&spec.role, &spec.name) else {
        return None;
    };
    if read.truncated
        || spec.nth.is_some()
        || !pressed_alike(role)
        || toggles(role, None)
        || matches!(spec.action, Some("set_value" | "type_text" | "drag"))
    {
        return None;
    }
    let needle = fold(name);
    let role_of = |element: &Value| {
        element
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let alike: Vec<&Value> = read
        .elements
        .iter()
        .filter(|element| element.get("display_only").and_then(Value::as_bool) != Some(true))
        .filter(|element| label_of(element).is_some_and(|label| fold(label) == needle))
        .filter(|element| {
            let other = role_of(element);
            !role_matches(role, &other) && pressed_alike(&other) && !toggles(&other, Some(element))
        })
        .collect();
    let visible: Vec<&Value> = alike
        .iter()
        .copied()
        .filter(|element| has_area(element))
        .collect();
    let alike = if visible.is_empty() { alike } else { visible };
    let alike = distinct(alike);
    (!alike.is_empty()).then_some(alike)
}

/// The elements with each listed once. macOS lists a table's cells again
/// under each AXColumn, as new elements with the same role, label and frame;
/// the first of them stands for the element.
fn distinct(found: Vec<&Value>) -> Vec<&Value> {
    let mut places: Vec<(&str, Option<&str>, &Value)> = Vec::new();
    found
        .into_iter()
        .filter(|element| {
            // A zero-size frame says nothing about where an element is.
            let Some(frame) = element
                .get("frame")
                .filter(|frame| frame.is_object() && has_area(element))
            else {
                return true;
            };
            let place = (
                element
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                label_of(element),
                frame,
            );
            if places.contains(&place) {
                return false;
            }
            places.push(place);
            true
        })
        .collect()
}

/// What a lookup that used another role says, so the caller learns the role.
fn role_note_for(spec: &ElementSpec, used: &Value) -> String {
    let role = used
        .get("role")
        .and_then(Value::as_str)
        .map(role_family)
        .unwrap_or_default();
    format!(
        "no {} here, so it used the {role} of that name, {}; name it as role \"{role}\" next time",
        spec.describe(),
        describe_element(used)
    )
}

/// Nothing of the role named, and several elements of a role pressed alike
/// have the exact name: no one of them is the one meant. A poll waits for the
/// window to settle, as the role named may yet appear.
fn several_alike(read: &Read, spec: &ElementSpec, alike: &[&Value]) -> Miss {
    let listed: Vec<String> = alike
        .iter()
        .take(CANDIDATES_SHOWN)
        .map(|element| describe_element(element))
        .collect();
    let mut miss = Miss::new(
        "ambiguous",
        format!(
            "no {} in {}, and {} elements of other roles have that exact name; name the role \
             of the one meant: {}",
            spec.describe(),
            read.window.describe(),
            alike.len(),
            listed.join("; ")
        ),
    );
    miss.settle_digest = Some(digest(read));
    miss.other_roles = true;
    miss
}

/// `Ok((observed, role_note))` when the check holds against this read.
/// `role_note` is set when it held on an element of a role pressed alike
/// with the one named, because nothing had that role.
fn evaluate(check: &Check, read: &Read) -> Result<(Option<String>, Option<String>), Miss> {
    evaluate_with(check, read, true)
}

/// As [`evaluate`], with no element of another role standing in.
fn evaluate_as_named(check: &Check, read: &Read) -> Result<(Option<String>, Option<String>), Miss> {
    evaluate_with(check, read, false)
}

fn evaluate_with(
    check: &Check,
    read: &Read,
    stand_in: bool,
) -> Result<(Option<String>, Option<String>), Miss> {
    let element_spec = ElementSpec {
        nth: None,
        ..check.element.clone()
    };
    let mut structured = if element_spec.role.is_some() || element_spec.name.is_some() {
        matches(read, &element_spec)
    } else {
        Vec::new()
    };
    // Static text and other display-only rows are only in the markdown.
    let rows: Vec<&str> = read
        .markdown
        .lines()
        .map(str::trim)
        .filter(|line| row_matches(line, &check.element))
        .collect();
    let by_text_only = element_spec.role.is_none() && element_spec.name.is_none();
    let mut present = if by_text_only {
        !rows.is_empty()
    } else {
        !structured.is_empty() || (check.element.text.is_none() && !rows.is_empty())
    };
    // Nothing has the role named: the exact name on an element of a role
    // pressed alike holds a presence check, as a lookup would press it.
    let mut substituted = false;
    if stand_in && !present && !check.gone && check.element.text.is_none() {
        match other_roles(read, &check.element) {
            Some(alike) if alike.len() == 1 => {
                structured = alike;
                substituted = true;
                present = true;
            }
            Some(alike) => {
                return Err(several_alike(read, &check.element, &alike).in_window(&read.window));
            }
            None => {}
        }
    }
    let noted = |element: &Value| substituted.then(|| role_note_for(&check.element, element));
    let window = &read.window;
    if check.gone {
        return if present {
            let shown = structured
                .first()
                .map(|element| describe_element(element))
                .or_else(|| rows.first().map(|row| clip(row, 120)))
                .unwrap_or_default();
            Err(Miss::new(
                "still_present",
                format!(
                    "{} is still shown in {}: {shown}",
                    check.element.describe(),
                    window.describe()
                ),
            )
            .in_window(window))
        } else {
            Ok((None, None))
        };
    }
    if !present {
        return Err(Miss::new(
            "not_found",
            format!(
                "no {} in {}{}",
                check.element.describe(),
                window.describe(),
                near_misses(read, &check.element)
            ),
        )
        .in_window(window));
    }
    let needs_fields = check.value.is_some()
        || check.value_contains.is_some()
        || check.enabled.is_some()
        || check.selected.is_some();
    if !needs_fields {
        let observed = structured
            .first()
            .map(|element| describe_element(element))
            .or_else(|| rows.first().map(|row| clip(row, 120)));
        return Ok((
            observed,
            structured.first().and_then(|element| noted(element)),
        ));
    }
    let pool: Vec<&Value> = match check.element.nth {
        Some(nth) => structured.get(nth).copied().into_iter().collect(),
        None => structured.clone(),
    };
    if let Some(element) = pool.iter().find(|element| fields_hold(check, element)) {
        return Ok((Some(describe_element(element)), noted(element)));
    }
    let shown = pool
        .iter()
        .take(CANDIDATES_SHOWN)
        .map(|element| describe_element(element))
        .collect::<Vec<_>>()
        .join("; ");
    Err(Miss::new(
        "unexpected_state",
        format!(
            "{} expected in {}, found {}",
            check.describe(),
            window.describe(),
            if shown.is_empty() {
                "no addressable match".to_owned()
            } else {
                shown
            }
        ),
    )
    .in_window(window))
}

fn fields_hold(check: &Check, element: &Value) -> bool {
    let value = element
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some(expected) = &check.value {
        if value.trim() != expected.trim() {
            return false;
        }
    }
    if let Some(expected) = &check.value_contains {
        if !fold(value).contains(&fold(expected)) {
            return false;
        }
    }
    if let Some(expected) = check.enabled {
        // Elements report `enabled` only when the platform knows it.
        if element
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true)
            != expected
        {
            return false;
        }
    }
    if let Some(expected) = check.selected {
        // A mixed checkbox reads neither checked nor not checked.
        if mixed_toggle(element) || selected_state(element).unwrap_or(false) != expected {
            return false;
        }
    }
    true
}

/// A toggle control's value that says it is mixed (indeterminate): "2" on
/// macOS, "mixed" elsewhere.
fn mixed_value(element: &Value) -> bool {
    element
        .get("value")
        .and_then(Value::as_str)
        .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "2" | "mixed"))
}

fn toggle_role(element: &Value) -> bool {
    element
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|role| {
            matches!(
                role_family(role).as_str(),
                "checkbox" | "radiobutton" | "switch"
            ) || matches!(bare_role(role).as_str(), "togglebutton" | "checkmenuitem")
        })
}

fn mixed_toggle(element: &Value) -> bool {
    toggle_role(element) && mixed_value(element)
}

/// An element's on/off state. For a toggle control (checkbox, radio,
/// switch) its checked value ("1"/"0", "true"/"false", "on"/"off") wins:
/// Chromium reports web checkboxes as value "1" with AXSelected false,
/// because AXSelected means list selection, not checked. A mixed toggle
/// has none. Otherwise the platform's `selected` flag, else that value.
fn selected_state(element: &Value) -> Option<bool> {
    if mixed_toggle(element) {
        return None;
    }
    let checked = element
        .get("value")
        .and_then(Value::as_str)
        .and_then(|value| match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "checked" => Some(true),
            "0" | "false" | "off" | "unchecked" => Some(false),
            _ => None,
        });
    let toggle = element
        .get("role")
        .and_then(Value::as_str)
        .map(role_family)
        .is_some_and(|family| matches!(family.as_str(), "checkbox" | "radiobutton" | "switch"));
    if toggle && checked.is_some() {
        return checked;
    }
    element.get("selected").and_then(Value::as_bool).or(checked)
}

/// A checkbox's or switch's state, as `toggle_state` reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Toggle {
    Checked,
    NotChecked,
    /// Indeterminate: neither, so it is never "already" in a wanted state.
    Mixed,
}

/// A checkbox's or switch's checked state, or None when the element is no
/// such control or its state cannot be read.
pub(crate) fn toggle_state(element: &Value) -> Option<Toggle> {
    let role = element.get("role").and_then(Value::as_str)?;
    let bare = bare_role(role);
    let toggle = role_family(role) == "checkbox"
        || matches!(bare.as_str(), "switch" | "togglebutton" | "checkmenuitem");
    if !toggle {
        return None;
    }
    if mixed_value(element) {
        return Some(Toggle::Mixed);
    }
    selected_state(element).map(|on| {
        if on {
            Toggle::Checked
        } else {
            Toggle::NotChecked
        }
    })
}

/// Display-only rows (static text and other rows without an element index)
/// that match `spec`, parsed into {role, label, value, text}. Scripts read
/// values such as "Ticket: 4F2K" from these; they cannot be acted on.
pub(crate) fn display_rows(read: &Read, spec: &ElementSpec) -> Vec<Value> {
    if spec.role.is_none() && spec.name.is_none() && spec.text.is_none() {
        return Vec::new();
    }
    read.markdown
        .lines()
        .map(str::trim)
        .filter_map(|line| line.strip_prefix("- "))
        .filter(|rest| !rest.starts_with('['))
        .filter_map(|rest| {
            let role = rest.split_whitespace().next()?.to_owned();
            let after = rest[role.len()..].trim_start();
            let quoted = |text: &str| -> Option<String> {
                let inner = text.strip_prefix('"')?;
                inner.find('"').map(|end| inner[..end].to_owned())
            };
            let label = quoted(after).or_else(|| {
                let open = after.rfind('(')?;
                after[open + 1..].strip_suffix(')').map(str::to_owned)
            });
            let value = after.find("= ").and_then(|at| quoted(&after[at + 2..]));
            let folded = fold(rest);
            if let Some(role_wanted) = &spec.role {
                if !role_matches(role_wanted, &role) {
                    return None;
                }
            }
            if let Some(name) = &spec.name {
                let matched = if spec.exact {
                    label
                        .as_deref()
                        .is_some_and(|label| fold(label) == fold(name))
                } else {
                    has_word_start(&folded, &fold(name))
                };
                if !matched {
                    return None;
                }
            }
            if let Some(text) = &spec.text {
                if !folded.contains(&fold(text)) {
                    return None;
                }
            }
            Some(json!({
                "role": role,
                "label": label,
                "value": value,
                "text": rest,
                "display_only": true,
            }))
        })
        .collect()
}

fn row_matches(row: &str, spec: &ElementSpec) -> bool {
    if !row.starts_with("- ") {
        return false;
    }
    let folded = fold(row);
    if let Some(text) = &spec.text {
        if !folded.contains(&fold(text)) {
            return false;
        }
    }
    if let Some(name) = &spec.name {
        let matched = if spec.exact {
            row_label(row).is_some_and(|label| fold(label) == fold(name))
        } else {
            has_word_start(&folded, &fold(name))
        };
        if !matched {
            return false;
        }
    }
    if let Some(role) = &spec.role {
        let row_role = row
            .trim_start_matches("- ")
            .trim_start_matches(|c: char| c == '[' || c.is_ascii_digit() || c == ']')
            .split_whitespace()
            .next()
            .unwrap_or("");
        if !role_matches(role, row_role) {
            return false;
        }
    }
    spec.text.is_some() || spec.name.is_some()
}

/// The quoted label of a tree row such as `- [3] AXButton "Delete" ...`.
fn row_label(row: &str) -> Option<&str> {
    let rest = row.trim_start_matches("- ");
    let rest = match rest.strip_prefix('[') {
        Some(indexed) => indexed.split_once("] ")?.1,
        None => rest,
    };
    let after_role = rest.split_once(' ')?.1.trim_start();
    let inner = after_role.strip_prefix('"')?;
    inner.find('"').map(|end| &inner[..end])
}

fn near_misses(read: &Read, spec: &ElementSpec) -> String {
    // Same role, any name: the usual slip is a near-miss label.
    let relaxed = ElementSpec {
        role: spec.role.clone(),
        ..Default::default()
    };
    let pool: Vec<&Value> = if spec.role.is_some() {
        matches(read, &relaxed)
    } else if spec.name.is_some() {
        // Any role: only elements sharing a word with the name (below).
        read.elements
            .iter()
            .filter(|element| element.get("display_only").and_then(Value::as_bool) != Some(true))
            .collect()
    } else {
        Vec::new()
    };
    // Rank by the words a label shares with the wanted name, so "Update
    // event" is offered for "Create event" ahead of unrelated buttons, and
    // look across roles too: the element may be a link, not a button.
    let shared = |element: &Value| -> usize {
        let Some(name) = &spec.name else {
            return 0;
        };
        let Some(label) = label_of(element) else {
            return 0;
        };
        let label_words = words(label);
        words(name)
            .iter()
            .filter(|word| label_words.contains(word))
            .count()
    };
    let mut ranked: Vec<(usize, &Value)> = pool
        .iter()
        .copied()
        .filter(|element| label_of(element).is_some())
        .map(|element| (shared(element), element))
        .collect();
    if spec.role.is_some() && spec.name.is_some() {
        for element in &read.elements {
            let score = shared(element);
            if score > 0
                && element.get("display_only").and_then(Value::as_bool) != Some(true)
                && !ranked.iter().any(|(_, seen)| std::ptr::eq(*seen, element))
            {
                ranked.push((score, element));
            }
        }
    }
    if spec.role.is_none() {
        ranked.retain(|(score, _)| *score > 0);
    }
    ranked.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    let named: Vec<String> = ranked
        .iter()
        .take(CANDIDATES_SHOWN)
        .map(|(_, element)| describe_element(element))
        .collect();
    if named.is_empty() {
        if read.elements.is_empty() {
            "; the window has no readable elements".to_owned()
        } else {
            String::new()
        }
    } else {
        format!("; nearest: {}", named.join("; "))
    }
}

pub(crate) fn describe_element(element: &Value) -> String {
    let role = element
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("element");
    let mut out = match element.get("element_index").and_then(Value::as_u64) {
        Some(index) => format!("[{index}] {role}"),
        None => role.to_owned(),
    };
    if let Some(label) = label_of(element) {
        out.push_str(&format!(" \"{}\"", clip(label, 60)));
    }
    if let Some(value) = element.get("value").and_then(Value::as_str) {
        if Some(value) != label_of(element) {
            out.push_str(&format!(" value=\"{}\"", clip(value, 60)));
        }
    }
    if element.get("enabled").and_then(Value::as_bool) == Some(false) {
        out.push_str(" disabled");
    }
    if element.get("selected").and_then(Value::as_bool) == Some(true) {
        out.push_str(" selected");
    }
    out
}

/// Lowercase words of two or more characters.
fn words(text: &str) -> Vec<String> {
    fold(text)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() >= 2)
        .map(str::to_owned)
        .collect()
}

fn label_of(element: &Value) -> Option<&str> {
    element
        .get("label")
        .and_then(Value::as_str)
        .filter(|label| !label.trim().is_empty())
}

fn has_area(element: &Value) -> bool {
    let Some(frame) = element.get("frame") else {
        return true;
    };
    let dimension = |a: &str, b: &str| {
        frame
            .get(a)
            .or_else(|| frame.get(b))
            .and_then(Value::as_f64)
            .unwrap_or(1.0)
    };
    dimension("w", "width") > 0.0 && dimension("h", "height") > 0.0
}

fn text_matches(value: Option<&Value>, needle: &str) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| fold(text).contains(&fold(needle)))
}

/// Whether `needle` occurs in `haystack` starting at a word boundary, so
/// "ok" matches "OK" and "Ok, continue" but not "Bookmark".
fn has_word_start(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    haystack.match_indices(needle).any(|(at, _)| {
        haystack[..at]
            .chars()
            .next_back()
            .is_none_or(|before| !before.is_alphanumeric())
    })
}

fn fold(text: &str) -> String {
    // Names compare the way readings show them: trimmed, any run of
    // whitespace (including a newline) as one space, and in any case.
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn clip(text: &str, max: usize) -> String {
    let flat = text.replace('\n', " ");
    if flat.chars().count() <= max {
        flat
    } else {
        let mut out: String = flat.chars().take(max).collect();
        out.push('…');
        out
    }
}

fn first_text(result: &ToolResult) -> String {
    let text = result
        .content
        .iter()
        .find_map(|content| match content {
            Content::Text { text, .. } => Some(text.trim()),
            _ => None,
        })
        .unwrap_or("failed");
    clip(text.lines().next().unwrap_or(text), 300)
}

/// Role names models use, folded to one family per control kind, across the
/// macOS (AX), Windows (UIA) and Linux (AT-SPI) vocabularies.
pub(crate) fn role_family(role: &str) -> String {
    let normalized: String = role
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(|c| c.to_lowercase())
        .collect();
    let normalized = normalized
        .strip_prefix("ax")
        .unwrap_or(&normalized)
        .to_owned();
    let family = match normalized.as_str() {
        "button" | "pushbutton" | "togglebutton" => "button",
        "textfield" | "textarea" | "textbox" | "edit" | "entry" | "input" | "searchfield"
        | "securetextfield" | "passwordtext" | "text" => "textfield",
        "statictext" | "label" | "static" => "statictext",
        "link" | "hyperlink" => "link",
        "checkbox" | "checkbutton" | "check" => "checkbox",
        "radiobutton" | "radio" => "radiobutton",
        "popupbutton" | "combobox" | "menubutton" | "dropdown" | "select" => "popupbutton",
        "menuitem" | "menuitemcheckbox" | "menuitemradio" => "menuitem",
        "pagetab" | "tabitem" | "tab" => "tab",
        "image" | "img" | "icon" => "image",
        "row" | "listitem" | "tablerow" | "outlinerow" => "row",
        "cell" | "tablecell" | "gridcell" => "cell",
        other => return other.to_owned(),
    };
    family.to_owned()
}

fn role_matches(wanted: &str, actual: &str) -> bool {
    role_family(wanted) == role_family(actual)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn early_misses_retry_quickly_then_settle_on_the_poll_interval() {
        let long = Duration::from_secs(3);
        let pauses: Vec<_> = (0..5)
            .map(|misses| next_pause(misses, MS, long).unwrap())
            .collect();
        assert_eq!(
            pauses,
            [15 * MS, 30 * MS, 60 * MS, POLL_INTERVAL, POLL_INTERVAL]
        );
    }

    #[test]
    fn a_slow_read_keeps_the_fixed_cadence() {
        let long = Duration::from_secs(3);
        assert_eq!(next_pause(0, 40 * MS, long), Some(40 * MS));
        assert_eq!(next_pause(0, 400 * MS, long), Some(POLL_INTERVAL));
        assert_eq!(next_pause(5, 400 * MS, long), Some(POLL_INTERVAL));
    }

    #[test]
    fn a_short_timeout_reads_again_only_when_another_read_fits() {
        assert_eq!(next_pause(0, 2 * MS, 50 * MS), Some(15 * MS));
        assert_eq!(next_pause(3, 2 * MS, 50 * MS), Some(48 * MS));
        assert_eq!(next_pause(0, 20 * MS, 20 * MS), None);
        assert_eq!(next_pause(0, 30 * MS, 20 * MS), None);
        assert_eq!(next_pause(0, Duration::ZERO, Duration::ZERO), None);
    }

    fn read(elements: Vec<Value>, markdown: &str) -> Read {
        Read {
            window: Window {
                pid: 1,
                window_id: 2,
                app: Some("Demo".into()),
                title: Some("Doc".into()),
                on_screen: true,
            },
            elements,
            markdown: markdown.to_owned(),
            truncated: false,
            menus: true,
        }
    }

    fn element(index: u64, role: &str, label: &str) -> Value {
        json!({
            "element_index": index,
            "element_token": format!("s00000001:{index}"),
            "role": role,
            "label": label,
            "frame": {"x": 0, "y": index * 20, "w": 10, "h": 10},
        })
    }

    #[test]
    fn exact_name_beats_substring_and_roles_fold_across_platforms() {
        let read = read(
            vec![
                element(1, "AXButton", "Save As…"),
                element(2, "AXButton", "Save"),
                element(3, "AXTextField", "Save"),
            ],
            "",
        );
        let spec = ElementSpec {
            role: Some("button".into()),
            name: Some("save".into()),
            ..Default::default()
        };
        let found = pick(&read, &spec).unwrap();
        assert_eq!(found.element["element_index"], 2);
        let field = ElementSpec {
            role: Some("textbox".into()),
            name: Some("Save".into()),
            ..Default::default()
        };
        assert_eq!(pick(&read, &field).unwrap().element["element_index"], 3);
        assert_eq!(role_family("Push Button"), "button");
        assert_eq!(role_family("Hyperlink"), "link");
    }

    #[test]
    fn an_exact_name_ignores_runs_of_whitespace() {
        let read = read(
            vec![
                element(1, "AXButton", "  Save\n  changes "),
                element(2, "AXButton", "Save changes as"),
            ],
            "",
        );
        let spec = ElementSpec {
            role: Some("button".into()),
            name: Some("Save Changes".into()),
            ..Default::default()
        };
        assert_eq!(pick(&read, &spec).unwrap().element["element_index"], 1);
    }

    #[test]
    fn a_short_name_matches_whole_words_only() {
        let read = read(
            vec![
                element(1, "AXButton", "Bookmark this tab"),
                element(2, "AXButton", "Ok, continue"),
            ],
            "",
        );
        let spec = ElementSpec {
            role: Some("button".into()),
            name: Some("ok".into()),
            ..Default::default()
        };
        assert_eq!(pick(&read, &spec).unwrap().element["element_index"], 2);
        assert!(has_word_start("save as…", "as"));
        assert!(!has_word_start("bookmark", "ok"));
    }

    #[test]
    fn a_missing_cell_address_points_to_the_name_box() {
        let read = read(
            vec![element(3, "AXTextField", "A1")],
            "- [0] AXWindow \"Doc\"\n",
        );
        let spec = ElementSpec {
            role: Some("AXTextField".into()),
            name: Some("A8".into()),
            ..Default::default()
        };
        let miss = pick(&read, &spec).unwrap_err();
        assert!(miss.message.contains("Name Box"), "{}", miss.message);
        assert!(miss.message.contains("\"A8\\n\""), "{}", miss.message);
        let other = ElementSpec {
            name: Some("Save".into()),
            ..Default::default()
        };
        assert!(!pick(&read, &other)
            .unwrap_err()
            .message
            .contains("Name Box"));
        assert!(is_cell_address("AB120") && !is_cell_address("A0") && !is_cell_address("Q3 plan"));
    }

    #[test]
    fn a_row_without_an_index_says_to_click_it_by_pixel() {
        // v037b: the LibreOffice sheet tab "Controls" is an AXRadioButton row
        // with no actions; the miss offered the menu item "Form Controls".
        let read = read(
            vec![element(359, "AXMenuItem", "Form Controls")],
            "- [0] AXWindow \"Doc\"\n  - [99] AXButton \"Add\"\n    - AXRadioButton \"Controls\"\n",
        );
        let spec = ElementSpec {
            role: Some("AXRadioButton".into()),
            name: Some("Controls".into()),
            ..Default::default()
        };
        let miss = pick(&read, &spec).unwrap_err();
        assert_eq!(miss.code, "not_addressable");
        assert!(
            miss.message.contains("no element index"),
            "{}",
            miss.message
        );
        assert!(miss.message.contains("by pixel"), "{}", miss.message);
        assert!(!miss.worth_waiting());
    }

    #[test]
    fn a_tie_goes_to_the_exact_role_or_what_the_tool_can_use() {
        // v037a: set_value name "Reason" matched the label and the field.
        let reason = read(
            vec![
                element(31, "AXStaticText", "Reason"),
                element(32, "AXTextArea", "Reason"),
            ],
            "",
        );
        let by_name = |action| ElementSpec {
            name: Some("Reason".into()),
            action,
            ..Default::default()
        };
        let set = pick(&reason, &by_name(Some("set_value"))).unwrap();
        assert_eq!(set.element["element_index"], 32);
        let click = pick(&reason, &by_name(Some("click"))).unwrap();
        assert_eq!(click.element["element_index"], 32);
        // Without a known tool the tie stays a tie.
        assert_eq!(pick(&reason, &by_name(None)).unwrap_err().code, "ambiguous");

        // v037a: role "textfield" matched AXTextField "A1" and AXTextArea "A1".
        let cells = read(
            vec![
                element(3, "AXTextField", "A1"),
                element(67, "AXTextArea", "A1"),
            ],
            "",
        );
        let field = ElementSpec {
            role: Some("textfield".into()),
            name: Some("A1".into()),
            ..Default::default()
        };
        assert_eq!(pick(&cells, &field).unwrap().element["element_index"], 3);
        // Two of the exact role stay ambiguous.
        let twins = read(
            vec![element(1, "AXButton", "OK"), element(2, "AXButton", "OK")],
            "",
        );
        let ok = ElementSpec {
            role: Some("button".into()),
            name: Some("OK".into()),
            action: Some("click"),
            ..Default::default()
        };
        assert_eq!(pick(&twins, &ok).unwrap_err().code, "ambiguous");
    }

    #[test]
    fn a_display_only_row_is_never_an_action_target() {
        let mut caption = element(4, "AXStaticText", "Total");
        caption["display_only"] = json!(true);
        let total = ElementSpec {
            name: Some("Total".into()),
            action: Some("click"),
            ..Default::default()
        };
        let alone = read(vec![caption.clone()], "");
        assert_eq!(pick(&alone, &total).unwrap_err().code, "not_found");
        let with_control = read(vec![caption, element(5, "AXButton", "Total")], "");
        assert_eq!(
            pick(&with_control, &total).unwrap().element["element_index"],
            5
        );
    }

    #[test]
    fn a_miss_lists_labels_sharing_a_word_first_across_roles() {
        // v036: "Create event" had become "Update event"; the miss listed
        // the first five buttons instead.
        let mut elements: Vec<Value> = [
            "Aster kickoff",
            "Boreal review",
            "Cinder decision",
            "Dune handoff",
            "Lighthouse lunch",
            "Update event",
        ]
        .iter()
        .enumerate()
        .map(|(at, label)| element(at as u64 + 1, "AXButton", label))
        .collect();
        elements.push(element(9, "AXLink", "Event history"));
        let read = read(elements, "");
        let spec = ElementSpec {
            role: Some("button".into()),
            name: Some("Create event".into()),
            ..Default::default()
        };
        let miss = pick(&read, &spec).unwrap_err();
        let nearest = miss.message.split("nearest: ").nth(1).unwrap();
        assert!(
            nearest.starts_with("[6] AXButton \"Update event\"; [9] AXLink \"Event history\""),
            "{nearest}"
        );

        // With no role, only labels sharing a word are offered.
        let any_role = ElementSpec {
            name: Some("event log".into()),
            ..Default::default()
        };
        let miss = pick(&read, &any_role).unwrap_err();
        assert!(!miss.message.contains("Aster"), "{}", miss.message);
        assert!(miss.message.contains("Update event"), "{}", miss.message);
    }

    #[test]
    fn a_miss_names_the_nearest_elements() {
        let read = read(vec![element(1, "AXButton", "Save Draft")], "");
        let spec = ElementSpec {
            role: Some("button".into()),
            name: Some("Submit".into()),
            ..Default::default()
        };
        let miss = pick(&read, &spec).unwrap_err();
        assert_eq!(miss.code, "not_found");
        assert!(
            miss.message
                .contains("nearest: [1] AXButton \"Save Draft\""),
            "{}",
            miss.message
        );
    }

    fn button(name: &str) -> ElementSpec {
        ElementSpec {
            role: Some("button".into()),
            name: Some(name.into()),
            exact: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_link_stands_in_for_a_button_of_the_same_exact_name() {
        // A web "Edit billing" control is a link; models ask for a button.
        let read = read(
            vec![
                element(3, "AXButton", "Cancel"),
                element(46, "AXLink", "Edit billing"),
                element(47, "AXLink", "Billing history"),
            ],
            "",
        );
        let found = pick(&read, &button("Edit billing")).unwrap();
        assert_eq!(found.element["element_index"], 46);
        // Without the stand-in, the lookup would have missed as before.
        let fallback = found.fallback.clone().unwrap();
        assert_eq!(fallback.code, "not_found");
        assert!(
            fallback
                .message
                .contains("nearest: [46] AXLink \"Edit billing\""),
            "{}",
            fallback.message
        );
        let note = found.role_note.unwrap();
        assert!(
            note.contains("no button \"Edit billing\" (exact) here, so it used the link")
                && note.contains("[46] AXLink \"Edit billing\"")
                && note.contains("role \"link\""),
            "{note}"
        );
        // And the other way round, and for a click that names no exactness.
        let read_button = read_with(vec![element(5, "AXButton", "Sign in")]);
        let link = ElementSpec {
            role: Some("link".into()),
            name: Some("sign in".into()),
            action: Some("click"),
            ..Default::default()
        };
        assert_eq!(
            pick(&read_button, &link).unwrap().element["element_index"],
            5
        );
        // A real match of the role named never gives way to a stand-in.
        let both = read_with(vec![
            element(1, "AXLink", "Edit billing"),
            element(2, "AXButton", "Edit billing"),
        ]);
        let found = pick(&both, &button("Edit billing")).unwrap();
        assert_eq!(found.element["element_index"], 2);
        assert!(found.role_note.is_none());
    }

    fn read_with(elements: Vec<Value>) -> Read {
        read(elements, "")
    }

    #[test]
    fn a_table_cell_repeated_under_its_column_is_one_element() {
        // macOS lists each cell again under AXColumn: same role, label and
        // frame, another index.
        let mut copy = element(5, "AXLink", "Juniper Dental");
        copy["frame"] = element(2, "AXLink", "Juniper Dental")["frame"].clone();
        let table = read_with(vec![
            element(1, "AXRow", ""),
            element(2, "AXLink", "Juniper Dental"),
            element(3, "AXLink", "Juniper Electric"),
            element(4, "AXColumn", ""),
            copy,
        ]);
        let spec = ElementSpec {
            role: Some("link".into()),
            name: Some("Juniper Dental".into()),
            ..Default::default()
        };
        assert_eq!(pick(&table, &spec).unwrap().element["element_index"], 2);
        // Named as a button, the link stands in once, not as two links.
        let stand_in = pick(&table, &button("Juniper Dental")).unwrap();
        assert_eq!(stand_in.element["element_index"], 2);
        assert!(stand_in.role_note.is_some());
        // A same-named link elsewhere is still a second element.
        let mut elsewhere = table.elements.clone();
        elsewhere.push(element(6, "AXLink", "Juniper Dental"));
        let miss = pick(&read_with(elsewhere), &spec).unwrap_err();
        assert_eq!(miss.code, "ambiguous");
        assert!(
            miss.message.contains("2 elements match"),
            "{}",
            miss.message
        );
        // `nth` counts the elements as the message lists them.
        assert!(miss.message.contains("nth 1: [6]"), "{}", miss.message);
        let mut elsewhere = table.elements.clone();
        elsewhere.push(element(6, "AXLink", "Juniper Dental"));
        let second = ElementSpec {
            nth: Some(1),
            ..spec.clone()
        };
        let found = pick(&read_with(elsewhere), &second).unwrap();
        assert_eq!(found.element["element_index"], 6);
        // Zero-size elements are never taken for one another.
        let mut hidden = element(7, "AXButton", "Remove");
        hidden["frame"] = json!({"x": 0, "y": 0, "w": 0, "h": 0});
        let mut other = element(8, "AXButton", "Remove");
        other["frame"] = hidden["frame"].clone();
        let miss = pick(&read_with(vec![hidden, other]), &button("Remove")).unwrap_err();
        assert_eq!(miss.code, "ambiguous");
    }

    #[test]
    fn a_stand_in_needs_one_exact_name_of_a_role_pressed_alike() {
        // Two links of that exact name: never guess between them.
        let twins = read_with(vec![
            element(1, "AXLink", "Edit billing"),
            element(2, "AXLink", "Edit billing"),
        ]);
        let miss = pick(&twins, &button("Edit billing")).unwrap_err();
        assert_eq!(miss.code, "ambiguous");
        assert!(
            miss.settle_digest.is_some(),
            "waits for the window to settle"
        );
        assert!(
            miss.message
                .contains("2 elements of other roles have that exact name")
                && miss.message.contains("[1] AXLink")
                && miss.message.contains("[2] AXLink"),
            "{}",
            miss.message
        );
        // Only a longer label: no stand-in, the usual miss.
        let longer = read_with(vec![element(1, "AXLink", "Edit billing details")]);
        let miss = pick(&longer, &button("Edit billing")).unwrap_err();
        assert_eq!(miss.code, "not_found");
        let loose = ElementSpec {
            exact: false,
            ..button("Edit billing")
        };
        assert_eq!(pick(&longer, &loose).unwrap_err().code, "not_found");
        // A role not pressed alike, or a toggle, never stands in: the usual
        // miss, which waits its whole time.
        for role in ["AXStaticText", "AXCheckBox", "AXMenuItem", "AXTextField"] {
            let other = read_with(vec![element(1, role, "Edit billing")]);
            let miss = pick(&other, &button("Edit billing")).unwrap_err();
            assert_eq!(miss.code, "not_found", "{role}");
            assert!(miss.worth_waiting(), "{role}");
        }
        // A toggle button, or a button with a pressed or checked state, does
        // not stand in for a link, and a toggle button asked for takes no link.
        let link_bold = ElementSpec {
            role: Some("link".into()),
            ..button("Bold")
        };
        let toggle_button = read_with(vec![element(1, "toggle button", "Bold")]);
        assert_eq!(
            pick(&toggle_button, &link_bold).unwrap_err().code,
            "not_found"
        );
        for (field, value) in [
            ("checked", json!(false)),
            ("pressed", json!(true)),
            ("selected", json!(true)),
            ("value", json!("0")),
        ] {
            let mut toggle = element(1, "push button", "Bold");
            toggle[field] = value;
            let link = ElementSpec {
                role: Some("link".into()),
                ..button("Bold")
            };
            assert_eq!(
                pick(&read_with(vec![toggle]), &link).unwrap_err().code,
                "not_found",
                "{field}"
            );
        }
        let toggle = ElementSpec {
            role: Some("toggle button".into()),
            ..button("Bold")
        };
        let bold = read_with(vec![element(1, "link", "Bold")]);
        assert_eq!(pick(&bold, &toggle).unwrap_err().code, "not_found");
        // Typing, or a pick by position, keeps the role named.
        let link = read_with(vec![element(1, "AXLink", "Edit billing")]);
        for spec in [
            ElementSpec {
                action: Some("set_value"),
                ..button("Edit billing")
            },
            ElementSpec {
                nth: Some(0),
                ..button("Edit billing")
            },
        ] {
            assert_eq!(pick(&link, &spec).unwrap_err().code, "not_found");
        }
    }

    #[test]
    fn a_truncated_read_takes_no_stand_in() {
        // The read stopped at its budget: a button of that name may lie past
        // the cut, so the link near the top is not taken, nor several links
        // called ambiguous.
        let mut cut = read_with(vec![element(1, "AXLink", "Edit billing")]);
        cut.truncated = true;
        let miss = pick(&cut, &button("Edit billing")).unwrap_err();
        assert_eq!(miss.code, "not_found");
        assert!(miss.settle_digest.is_none());
        cut.elements.push(element(2, "AXLink", "Edit billing"));
        assert_eq!(
            pick(&cut, &button("Edit billing")).unwrap_err().code,
            "not_found"
        );
        let check = Check::parse(&json!({"role": "button", "name": "Edit billing"}), 0).unwrap();
        assert_eq!(evaluate(&check, &cut).unwrap_err().code, "not_found");
    }

    #[test]
    fn a_presence_check_holds_on_the_stand_in_and_says_so() {
        let mut link = element(46, "AXLink", "Edit billing");
        link["enabled"] = json!(true);
        let read = read_with(vec![link]);
        let check = |raw: Value| Check::parse(&raw, 0).unwrap();
        let (observed, note) = evaluate(
            &check(
                json!({"role": "button", "name": "Edit billing", "exact": true, "enabled": true}),
            ),
            &read,
        )
        .unwrap();
        assert_eq!(observed.unwrap(), "[46] AXLink \"Edit billing\"");
        assert!(note.unwrap().contains("used the link"));
        // A gone check stays about the role named.
        assert!(evaluate(
            &check(json!({"role": "button", "name": "Edit billing", "gone": true})),
            &read
        )
        .is_ok());
        // Only static text by that name: not found, waiting its whole time.
        let text = read_with(vec![element(1, "AXStaticText", "Edit billing")]);
        let miss = evaluate(
            &check(json!({"role": "button", "name": "Edit billing"})),
            &text,
        )
        .unwrap_err();
        assert_eq!(miss.code, "not_found");
        assert!(miss.settle_digest.is_none());
    }

    #[test]
    fn a_stand_in_waits_for_a_window_whose_content_stops_changing() {
        let mut settle = Settle::default();
        let age = |settle: &mut Settle| {
            settle.since = settle
                .since
                .map(|(_, digest)| (Instant::now() - OTHER_ROLE_SETTLE, digest));
        };
        let page = |label: &str| {
            digest(&read_with(vec![
                element(1, "AXLink", "Save"),
                element(2, "AXStaticText", label),
            ]))
        };
        assert!(
            !settle.settled(Some(page("Loading"))),
            "first sight starts the clock"
        );
        age(&mut settle);
        // Same element count, other content: the window is still changing.
        assert!(!settle.settled(Some(page("Loaded"))), "changed: start over");
        age(&mut settle);
        assert!(
            settle.settled(Some(page("Loaded"))),
            "unchanged for the settle time"
        );
        assert!(!settle.settled(None), "any other result starts over");
        // A read's tokens change every time; its content does not.
        let mut again = element(1, "AXLink", "Save");
        again["element_token"] = json!("s00000002:1");
        assert_eq!(
            digest(&read_with(vec![element(1, "AXLink", "Save")])),
            digest(&read_with(vec![again]))
        );
    }

    #[test]
    fn checks_read_values_static_text_and_absence() {
        let mut field = element(5, "AXTextField", "Email");
        field["value"] = json!("ada@example.com");
        let read = read(
            vec![field],
            "- [0] AXWindow \"Doc\"\n  - AXStaticText \"Saved to disk\"\n  - [5] AXTextField \"Email\"",
        );
        let check = |raw: Value| Check::parse(&raw, 0).unwrap();
        assert!(evaluate(
            &check(json!({"role": "textfield", "name": "email", "value": "ada@example.com"})),
            &read
        )
        .is_ok());
        let wrong = evaluate(&check(json!({"name": "Email", "value": "bob"})), &read).unwrap_err();
        assert_eq!(wrong.code, "unexpected_state");
        assert!(
            wrong.message.contains("value=\"ada@example.com\""),
            "{}",
            wrong.message
        );
        assert!(evaluate(&check(json!({"text": "saved to disk"})), &read).is_ok());
        assert!(evaluate(&check(json!({"text": "Error", "gone": true})), &read).is_ok());
        let still = evaluate(&check(json!({"text": "Saved", "gone": true})), &read).unwrap_err();
        assert_eq!(still.code, "still_present");
    }

    #[test]
    fn an_exact_name_never_takes_a_longer_label() {
        let read = read(
            vec![element(4, "AXButton", "Delete all")],
            "- [0] AXWindow \"Doc\"\n  - [4] AXButton \"Delete all\"\n  - AXStaticText \"Delete all rows\"",
        );
        let loose = ElementSpec {
            role: Some("button".into()),
            name: Some("delete".into()),
            ..Default::default()
        };
        assert_eq!(pick(&read, &loose).unwrap().element["element_index"], 4);
        let exact = ElementSpec {
            exact: true,
            ..loose
        };
        assert_eq!(pick(&read, &exact).unwrap_err().code, "not_found");
        let whole = ElementSpec {
            name: Some("DELETE ALL".into()),
            ..exact.clone()
        };
        assert_eq!(pick(&read, &whole).unwrap().element["element_index"], 4);
        let check = |raw: Value| Check::parse(&raw, 0).unwrap();
        assert!(evaluate(&check(json!({"name": "Delete"})), &read).is_ok());
        assert_eq!(
            evaluate(&check(json!({"name": "Delete", "exact": true})), &read)
                .unwrap_err()
                .code,
            "not_found"
        );
        assert!(evaluate(
            &check(json!({"role": "button", "name": "delete all", "exact": true, "enabled": true})),
            &read
        )
        .is_ok());
        assert_eq!(
            row_label("- [4] AXButton \"Delete all\" (x)"),
            Some("Delete all")
        );
        assert_eq!(row_label("- AXStaticText \"Saved\""), Some("Saved"));
        assert_eq!(row_label("- AXGroup"), None);
    }

    #[test]
    fn selected_falls_back_to_a_checkbox_value() {
        let mut checkbox = element(3, "AXCheckBox", "Accept terms");
        checkbox["value"] = json!("1");
        // As Chromium reports it: checked, but not list-selected.
        checkbox["selected"] = json!(false);
        let read = read(vec![checkbox], "");
        let check = Check::parse(
            &json!({"role": "checkbox", "name": "Accept terms", "selected": true}),
            0,
        )
        .unwrap();
        assert!(evaluate(&check, &read).is_ok());
        let check = Check::parse(
            &json!({"role": "checkbox", "name": "Accept terms", "selected": false}),
            0,
        )
        .unwrap();
        assert_eq!(
            evaluate(&check, &read).unwrap_err().code,
            "unexpected_state"
        );
    }

    #[test]
    fn check_parsing_rejects_unclear_predicates() {
        for (raw, needle) in [
            (json!({}), "needs `role`, `name` or `text`"),
            (json!({"name": "x", "bogus": 1}), "unknown field `bogus`"),
            (
                json!({"name": "x", "gone": true, "value": "y"}),
                "cannot be combined",
            ),
            (json!({"text": "x", "value": "y"}), "need `role` or `name`"),
            (json!({"name": "x", "timeout_ms": 60000}), "timeout_ms"),
            (json!({"name": "x", "label": "y"}), "not both"),
        ] {
            let error = Check::parse(&raw, 0).unwrap_err();
            assert!(error.contains(needle), "{raw}: {error}");
        }
    }

    #[test]
    fn selector_keys_leave_the_action_arguments() {
        let mut args =
            json!({"role": "button", "name": "Go", "app": "Safari", "pid": 3, "count": 2})
                .as_object()
                .cloned()
                .unwrap();
        let (window, element) = take_selector(&mut args).unwrap();
        assert_eq!(window.app.as_deref(), Some("Safari"));
        assert_eq!(window.pid, Some(3));
        assert_eq!(element.name.as_deref(), Some("Go"));
        assert_eq!(args.keys().collect::<Vec<_>>(), ["count", "pid"]);
    }
}
