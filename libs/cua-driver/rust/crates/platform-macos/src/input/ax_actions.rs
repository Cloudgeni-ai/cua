// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AX action dispatch — the preferred click/interaction path for indexed elements.

use crate::ax::bindings::*;
use core_foundation::base::{CFEqual, CFRelease, CFRetain, CFTypeRef};

const MAX_SELECTION_ANCESTORS: usize = 8;

fn is_selectable_container_role(role: &str) -> bool {
    matches!(role, "AXRow" | "AXCell" | "AXListItem" | "AXImage")
}

/// Roles a click presses rather than selects: a click on one is never taken
/// as a selection of the item it sits in.
fn is_control_role(role: &str) -> bool {
    matches!(
        role,
        "AXButton"
            | "AXCheckBox"
            | "AXRadioButton"
            | "AXPopUpButton"
            | "AXMenuButton"
            | "AXDisclosureTriangle"
            | "AXLink"
            | "AXSlider"
            | "AXIncrementor"
            | "AXComboBox"
    )
}

/// Roles that hold a collection's items. The nearest one owns the item a
/// click landed in, so the selection walk never goes above it: anything
/// further up belongs to another item.
fn is_collection_role(role: &str) -> bool {
    matches!(role, "AXList" | "AXOutline" | "AXTable" | "AXGrid")
}

/// The read-back that confirmed a selection `select_nearest_container`
/// reported for `role`, as its result names it.
pub fn selection_read_back(role: &str) -> &'static str {
    if role == "AXList" {
        "AXSelectedChildren holds the item"
    } else {
        "AXSelected=true"
    }
}

/// Why the selection fallback runs, which decides what it may select.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionIntent {
    /// A plain click on an element that offers no `AXPress`, such as an item's
    /// name: selecting the item is what the click means, so an item that
    /// reports no selection of its own may be selected through its list. A
    /// control (a button, checkbox, link and the like) is never taken as its
    /// item.
    ClickOnItem,
    /// An advertised `AXPress` failed. Only when the pressed element is itself
    /// an item (a row, cell, list item or icon, as Finder rows that claim a
    /// press but refuse it) is that item selected, never through a list; the
    /// press was for the element, so selecting anything else would report a
    /// press that never happened as done.
    AfterFailedPress,
}

impl SelectionIntent {
    /// The intent of a fallback for a click whose element does or does not
    /// advertise the press it was asked for.
    pub fn for_press(press_advertised: bool) -> Self {
        if press_advertised {
            Self::AfterFailedPress
        } else {
            Self::ClickOnItem
        }
    }
}

/// The accessibility reads and writes the nearest-container selection walk
/// needs, so the walk itself can be checked against a fake tree.
trait SelectionTree {
    type Node;
    fn role(&self, node: &Self::Node) -> String;
    fn selected(&self, node: &Self::Node) -> Option<bool>;
    /// Write `AXSelected = true`; whether macOS accepted the write.
    fn select(&self, node: &Self::Node) -> bool;
    fn parent(&self, node: &Self::Node) -> Option<Self::Node>;
    /// Whether `list` takes its selection as `AXSelectedChildren`.
    fn selects_children(&self, list: &Self::Node) -> bool;
    /// Write `list`'s `AXSelectedChildren` as just `child`. The write's own
    /// status is not reported: see `select_nearest`.
    fn select_child(&self, list: &Self::Node, child: &Self::Node);
    /// Whether `list`'s `AXSelectedChildren` now holds `child`.
    fn child_selected(&self, list: &Self::Node, child: &Self::Node) -> bool;
}

/// The walk behind `select_nearest_container`: the role of the element it
/// selected, or `None` when it selected nothing.
///
/// A list whose items report no `AXSelected` of their own (the column view of
/// Finder and of the Open and Save panels: each column is an `AXList` of
/// `AXGroup` items, each holding the item's name as an `AXTextField`) is
/// selected through the list's `AXSelectedChildren`, as a click on the item
/// would. AppKit can answer that write with an error
/// (`kAXErrorAttributeUnsupported`) although it applied it, so only the
/// read-back decides. Only a click on an item (`SelectionIntent::ClickOnItem`)
/// selects through a list.
///
/// The walk stops at the nearest collection (`is_collection_role`): if that
/// list refuses the item, nothing further up is selected in its place.
fn select_nearest<T: SelectionTree>(
    tree: &T,
    start: T::Node,
    intent: SelectionIntent,
) -> Option<String> {
    let start_role = tree.role(&start);
    let start_allowed = match intent {
        SelectionIntent::ClickOnItem => !is_control_role(&start_role),
        SelectionIntent::AfterFailedPress => is_selectable_container_role(&start_role),
    };
    if !start_allowed {
        return None;
    }
    let mut current = start;
    let mut child: Option<T::Node> = None;
    for _ in 0..MAX_SELECTION_ANCESTORS {
        let role = tree.role(&current);
        if is_selectable_container_role(&role)
            && tree.selected(&current).is_some()
            && tree.select(&current)
            && tree.selected(&current) == Some(true)
        {
            return Some(role);
        }
        if role == "AXList" && intent == SelectionIntent::ClickOnItem {
            if let Some(item) = child.as_ref() {
                if tree.selects_children(&current) {
                    tree.select_child(&current, item);
                    if tree.child_selected(&current, item) {
                        return Some(role);
                    }
                }
            }
        }
        if is_collection_role(&role) {
            return None;
        }
        let parent = tree.parent(&current)?;
        child = Some(current);
        current = parent;
    }
    None
}

/// A retained AX element, released when dropped.
struct Retained(AXUIElementRef);

impl Drop for Retained {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0 as CFTypeRef) };
    }
}

struct LiveTree;

impl SelectionTree for LiveTree {
    type Node = Retained;
    fn role(&self, node: &Retained) -> String {
        unsafe { copy_string_attr(node.0, "AXRole") }.unwrap_or_default()
    }
    fn selected(&self, node: &Retained) -> Option<bool> {
        unsafe { copy_bool_attr(node.0, "AXSelected") }
    }
    fn select(&self, node: &Retained) -> bool {
        unsafe { set_bool_attr_true(node.0, "AXSelected") == kAXErrorSuccess }
    }
    fn parent(&self, node: &Retained) -> Option<Retained> {
        unsafe { copy_element_attr(node.0, "AXParent") }.map(Retained)
    }
    fn selects_children(&self, list: &Retained) -> bool {
        unsafe { is_attribute_settable(list.0, "AXSelectedChildren") }
    }
    fn select_child(&self, list: &Retained, child: &Retained) {
        unsafe { set_element_array_attr(list.0, "AXSelectedChildren", &[child.0]) };
    }
    fn child_selected(&self, list: &Retained, child: &Retained) -> bool {
        let selected = unsafe { copy_element_array_attr(list.0, "AXSelectedChildren") };
        let found = selected
            .iter()
            .any(|item| unsafe { CFEqual(*item as CFTypeRef, child.0 as CFTypeRef) } != 0);
        for item in selected {
            unsafe { CFRelease(item as CFTypeRef) };
        }
        found
    }
}

/// Select the nearest list-like element at or above `element_ptr` and confirm
/// the write through `AXSelected` (or the list's `AXSelectedChildren`) read-back.
///
/// Finder and other AppKit collection views commonly expose an item's label as
/// an actionable child (`AXTextField`) while the selectable object is its
/// parent `AXRow`. Neither object necessarily advertises `AXPress`, and Finder
/// can return `kAXErrorCannotComplete` for a press on the row. A pointer click
/// selects that row, so the AX equivalent is to set the row's `AXSelected`
/// attribute rather than treating the failed press as terminal.
///
/// Finder icon views expose each selectable file directly as an `AXImage` with
/// an `AXSelected` attribute, so that role is included alongside the standard
/// row-like containers. The fallback remains bounded and requires a successful
/// `AXSelected=true` read-back, so an arbitrary failed image/button press cannot
/// become a claimed success.
///
/// Column views expose no selectable row: the item's `AXGroup` is selected
/// through its parent `AXList` (see `select_nearest`), confirmed the same way,
/// but only for a click on an item, never after a failed press. After a failed
/// press only the pressed item itself is selected, a click on a control never
/// selects its item, and nothing above the nearest list is selected.
pub fn select_nearest_container(element_ptr: usize, intent: SelectionIntent) -> Option<String> {
    let start = element_ptr as AXUIElementRef;
    if start.is_null() {
        return None;
    }
    // The caller keeps its own reference; the walk holds one of its own.
    unsafe { CFRetain(start as CFTypeRef) };
    select_nearest(&LiveTree, Retained(start), intent)
}

/// Read the selection state of the nearest collection-like element without
/// mutating it. This is used to verify a coordinate fallback when AppKit
/// exposes `AXSelected` but refuses to set it directly (notably Finder icon
/// views).
pub fn nearest_container_selection_state(element_ptr: usize) -> Option<(String, bool)> {
    let mut current = element_ptr as AXUIElementRef;
    let mut owns_current = false;

    for _ in 0..MAX_SELECTION_ANCESTORS {
        let role = unsafe { copy_string_attr(current, "AXRole") }.unwrap_or_default();
        if is_selectable_container_role(&role) {
            if let Some(selected) = unsafe { copy_bool_attr(current, "AXSelected") } {
                if owns_current {
                    unsafe { CFRelease(current as CFTypeRef) };
                }
                return Some((role, selected));
            }
        }

        let parent = unsafe { copy_element_attr(current, "AXParent") };
        if owns_current {
            unsafe { CFRelease(current as CFTypeRef) };
        }
        current = parent?;
        owns_current = true;
    }

    if owns_current {
        unsafe { CFRelease(current as CFTypeRef) };
    }
    None
}

/// A retained selection context for proving the settled result of a modified
/// pointer click.
///
/// Reading only the target's `AXSelected` bit is insufficient for multi-select:
/// AppKit can expose a transient target transition while it is still resolving
/// the synthetic gesture, and a modifier-less outcome can replace the prior
/// selection with the target. Keep the target and every selected sibling alive
/// across delivery so callers can require both the intended target transition
/// and preservation of the pre-existing selection.
pub struct SelectionReadback {
    role: String,
    target: AXUIElementRef,
    peer_model_observed: bool,
    previously_selected_peers: Vec<AXUIElementRef>,
}

impl SelectionReadback {
    pub fn role(&self) -> &str {
        &self.role
    }

    pub fn observe(&self) -> Option<(bool, bool)> {
        let target_selected = unsafe { copy_bool_attr(self.target, "AXSelected") }?;
        let peers_preserved = self.peer_model_observed
            && self
                .previously_selected_peers
                .iter()
                .all(|&peer| unsafe { copy_bool_attr(peer, "AXSelected") } == Some(true));
        Some((target_selected, peers_preserved))
    }
}

impl Drop for SelectionReadback {
    fn drop(&mut self) {
        unsafe {
            CFRelease(self.target as CFTypeRef);
            for peer in self.previously_selected_peers.drain(..) {
                CFRelease(peer as CFTypeRef);
            }
        }
    }
}

/// Capture the nearest selectable container and its currently-selected peers.
/// Returns `None` when the platform does not expose a readable selection model;
/// callers must then leave the action unverifiable instead of inventing proof.
pub fn capture_nearest_container_selection(element_ptr: usize) -> Option<SelectionReadback> {
    let mut current = element_ptr as AXUIElementRef;
    let mut owns_current = false;

    for _ in 0..MAX_SELECTION_ANCESTORS {
        let role = unsafe { copy_string_attr(current, "AXRole") }.unwrap_or_default();
        if is_selectable_container_role(&role)
            && unsafe { copy_bool_attr(current, "AXSelected") }.is_some()
        {
            if !owns_current {
                unsafe { CFRetain(current as CFTypeRef) };
            }
            let target = current;
            let parent = unsafe { copy_element_attr(target, "AXParent") };
            let mut peers = Vec::new();
            let mut peer_model_observed = false;
            if let Some(parent) = parent {
                for child in unsafe { copy_children(parent) } {
                    let is_target =
                        unsafe { CFEqual(child as CFTypeRef, target as CFTypeRef) != 0 };
                    peer_model_observed |= is_target;
                    if !is_target && unsafe { copy_bool_attr(child, "AXSelected") } == Some(true) {
                        peers.push(child);
                    } else {
                        unsafe { CFRelease(child as CFTypeRef) };
                    }
                }
                unsafe { CFRelease(parent as CFTypeRef) };
            }
            return Some(SelectionReadback {
                role,
                target,
                peer_model_observed,
                previously_selected_peers: peers,
            });
        }

        let parent = unsafe { copy_element_attr(current, "AXParent") };
        if owns_current {
            unsafe { CFRelease(current as CFTypeRef) };
        }
        current = parent?;
        owns_current = true;
    }

    if owns_current {
        unsafe { CFRelease(current as CFTypeRef) };
    }
    None
}

/// The live `AXEnabled` read said the target is disabled, so nothing was sent.
/// Tools turn this into a structured `element_disabled` refusal.
#[derive(Debug, thiserror::Error)]
#[error(
    "refusing {action}: the target reports AXEnabled=false, so the app would ignore it. \
     Nothing was sent. Snapshot again and act once the element reports enabled"
)]
pub struct ElementDisabled {
    pub action: String,
}

impl ElementDisabled {
    pub const CODE: &'static str = "element_disabled";
}

fn ensure_ax_enabled(enabled: Option<bool>, action: &str) -> anyhow::Result<()> {
    if enabled == Some(false) {
        return Err(ElementDisabled {
            action: action.to_owned(),
        }
        .into());
    }
    Ok(())
}

/// Refuse AX actions that macOS reports as disabled.
///
/// This must be checked immediately before dispatch rather than trusting the
/// cached snapshot value: foreground delivery can make a menu item live after
/// it was resolved, while backgrounding can disable it in the other direction.
pub fn ensure_ax_action_enabled(element_ptr: usize, action: &str) -> anyhow::Result<()> {
    let enabled = unsafe { copy_bool_attr(element_ptr as AXUIElementRef, "AXEnabled") };
    ensure_ax_enabled(enabled, action)
}

/// How long a read made right after a foreground activation waits for a
/// control that reports disabled to become enabled.
const ACTIVATION_ENABLE_SETTLE: std::time::Duration = std::time::Duration::from_millis(750);
const ACTIVATION_ENABLE_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// Like [`ensure_ax_action_enabled`], for a read made right after a foreground
/// activation. The window reports focus before the app has handled its
/// activation, so a control that is enabled only while the app is active can
/// still read `AXEnabled=false` for a moment. Re-read until it reports enabled
/// or the settle window ends, then refuse. A control that stays disabled costs
/// one settle window before the refusal.
pub fn ensure_ax_action_enabled_after_activation(
    element_ptr: usize,
    action: &str,
) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + ACTIVATION_ENABLE_SETTLE;
    loop {
        let enabled = unsafe { copy_bool_attr(element_ptr as AXUIElementRef, "AXEnabled") };
        if enabled != Some(false) || std::time::Instant::now() >= deadline {
            return ensure_ax_enabled(enabled, action);
        }
        crate::timing::sleep(ACTIVATION_ENABLE_POLL);
    }
}

/// Perform an AX action on a cached element.
pub fn perform_ax_action(element_ptr: usize, action: &str) -> anyhow::Result<()> {
    let advertised = unsafe { copy_action_names(element_ptr as AXUIElementRef) };
    let ax_action = crate::ax::actions::wire_name(&advertised, action)?;
    ensure_ax_action_enabled(element_ptr, ax_action)?;
    let err = unsafe { perform_action(element_ptr as AXUIElementRef, ax_action) };

    if err == kAXErrorSuccess {
        Ok(())
    } else {
        anyhow::bail!("AXUIElementPerformAction({action}) failed with error {err}")
    }
}

/// The AX action named by a tool's `action` argument. Accepts the short
/// names (`press`, `show_menu`, ...) and the tree's spelling (`showalternateui`,
/// `AXShowAlternateUI`). An unknown name is an error: falling back to AXPress
/// would press a control the caller meant only to reveal.
pub fn map_action(action: &str) -> anyhow::Result<&'static str> {
    let key: String = action
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .collect::<String>()
        .to_lowercase();
    let key = key.strip_prefix("ax").unwrap_or(&key);
    Ok(match key {
        "press" | "click" => "AXPress",
        "showmenu" | "rightclick" => "AXShowMenu",
        "pick" => "AXPick",
        "confirm" => "AXConfirm",
        "cancel" => "AXCancel",
        "open" => "AXOpen",
        "showalternateui" => "AXShowAlternateUI",
        "showdefaultui" => "AXShowDefaultUI",
        _ => anyhow::bail!(
            "unknown action \"{action}\": use press, show_menu, pick, confirm, cancel, open, \
             show_alternate_ui or show_default_ui"
        ),
    })
}

/// Set AXFocused=true on an element (for pre-focusing before key press).
pub fn focus_element(element_ptr: usize) -> anyhow::Result<()> {
    let err = unsafe { set_bool_attr_true(element_ptr as AXUIElementRef, "AXFocused") };
    if err == kAXErrorSuccess {
        Ok(())
    } else {
        // Focus errors are often benign (element doesn't support focus).
        tracing::warn!("AXSetAttribute(AXFocused) returned {err}");
        Ok(())
    }
}

/// Report whether `element_ptr` is the application's currently focused element.
///
/// This is a read-only confirmation for the foreground typing rung: an
/// `AXFocused` write can be accepted by the element and then immediately
/// clobbered when AppKit installs the window's remembered first responder, so
/// "the write returned success" is not evidence that focus stuck. Identity is
/// compared with `CFEqual` because the app hands back a fresh `AXUIElementRef`
/// for the same underlying element.
///
/// A `false` return is deliberately conservative: an app whose
/// `AXFocusedUIElement` is unreadable reports not-focused, which at worst costs
/// one extra re-apply.
pub fn is_element_focused(pid: i32, element_ptr: usize) -> bool {
    unsafe {
        let Some(focused) = crate::ax::bindings::focused_element_of_pid(pid) else {
            return false;
        };
        let same = CFEqual(focused as CFTypeRef, element_ptr as CFTypeRef) != 0;
        CFRelease(focused as CFTypeRef);
        same
    }
}

/// Report whether `element_ptr` holds keyboard focus, by either readback.
///
/// The application's `AXFocusedUIElement` is the stronger signal, but for
/// web content (the Tauri fixture) in a background window it does not name
/// the DOM control even after the control took focus, so a targeted
/// background `press_key` was refused although the key would have landed.
/// Accept the control's own `AXFocused = true` too. A write that AppKit
/// clobbered reads back `false` either way.
pub fn element_has_keyboard_focus(pid: i32, element_ptr: usize) -> bool {
    is_element_focused(pid, element_ptr)
        || unsafe { copy_bool_attr(element_ptr as AXUIElementRef, "AXFocused") } == Some(true)
}

/// How long a focus write may take to show in the read-back.
const FOCUS_SETTLE: std::time::Duration = std::time::Duration::from_millis(300);

/// Whether `element_ptr` holds keyboard focus after a focus write, given the
/// app a moment to apply it. Chrome moves the focus to a web control
/// asynchronously: a number field reads `AXFocused = false` straight after
/// the write took, and true a few milliseconds later.
pub fn focus_settled(pid: i32, element_ptr: usize) -> bool {
    let deadline = std::time::Instant::now() + FOCUS_SETTLE;
    loop {
        if element_has_keyboard_focus(pid, element_ptr) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        crate::timing::sleep(std::time::Duration::from_millis(25));
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the addressed element did not acquire keyboard focus; no key was dispatched")]
pub struct KeyFocusUnconfirmed;

/// Focus `target` and confirm it holds keyboard focus before `dispatch` runs.
/// A target whose focus is not confirmed within 200ms fails with
/// [`KeyFocusUnconfirmed`] and nothing is dispatched; `None` dispatches as is.
pub fn with_confirmed_key_focus<T>(
    target: Option<usize>,
    mut focus: impl FnMut(usize) -> anyhow::Result<()>,
    mut is_focused: impl FnMut(usize) -> bool,
    dispatch: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if let Some(target) = target {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        loop {
            focus(target)?;
            if is_focused(target) {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(KeyFocusUnconfirmed.into());
            }
            crate::timing::sleep(std::time::Duration::from_millis(10));
        }
    }
    dispatch()
}

#[cfg(test)]
mod tests {
    #[test]
    fn action_names_accept_the_tree_spelling_and_refuse_unknown_ones() {
        use super::map_action;
        assert_eq!(map_action("press").unwrap(), "AXPress");
        assert_eq!(
            map_action("show_alternate_ui").unwrap(),
            "AXShowAlternateUI"
        );
        assert_eq!(map_action("showalternateui").unwrap(), "AXShowAlternateUI");
        assert_eq!(map_action("AXShowDefaultUI").unwrap(), "AXShowDefaultUI");
        assert_eq!(map_action("right_click").unwrap(), "AXShowMenu");
        // An unknown name must not fall back to pressing the control.
        assert!(map_action("hover").is_err());
    }

    use super::*;

    #[test]
    fn disabled_elements_are_refused_before_dispatch() {
        let error = ensure_ax_enabled(Some(false), "AXPick").unwrap_err();
        let disabled = error
            .downcast_ref::<ElementDisabled>()
            .expect("a disabled target is a typed refusal");
        assert_eq!(disabled.action, "AXPick");
        let message = error.to_string();
        assert!(message.contains("AXEnabled=false"));
        // A foreground retry does not enable a disabled control.
        assert!(!message.contains("foreground"));
        assert!(!message.contains("bring_to_front"));
    }

    #[test]
    fn enabled_or_unreported_state_is_allowed() {
        assert!(ensure_ax_enabled(Some(true), "AXPress").is_ok());
        assert!(ensure_ax_enabled(None, "AXPress").is_ok());
    }

    #[test]
    fn selection_fallback_is_limited_to_collection_item_roles() {
        for role in ["AXRow", "AXCell", "AXListItem", "AXImage"] {
            assert!(is_selectable_container_role(role), "{role}");
        }
        for role in ["AXButton", "AXTextField", "AXWindow", "AXOutline"] {
            assert!(!is_selectable_container_role(role), "{role}");
        }
        for role in ["AXList", "AXOutline", "AXTable", "AXGrid"] {
            assert!(is_collection_role(role), "{role}");
        }
        for role in ["AXGroup", "AXBrowser", "AXScrollArea", "AXRow"] {
            assert!(!is_collection_role(role), "{role}");
        }
        for role in ["AXButton", "AXCheckBox", "AXLink", "AXDisclosureTriangle"] {
            assert!(is_control_role(role), "{role}");
        }
        for role in ["AXTextField", "AXStaticText", "AXImage", "AXCell"] {
            assert!(!is_control_role(role), "{role}");
        }
        assert_eq!(selection_read_back("AXRow"), "AXSelected=true");
        assert_eq!(
            selection_read_back("AXList"),
            "AXSelectedChildren holds the item"
        );
    }

    /// A fake accessibility tree: each node's role, parent, `AXSelected`, and
    /// for a list, whether it takes `AXSelectedChildren` and what it holds.
    #[derive(Default)]
    struct FakeTree {
        roles: Vec<&'static str>,
        parents: Vec<Option<usize>>,
        selected: std::cell::RefCell<Vec<Option<bool>>>,
        /// `AXSelected` writes the node ignores (it reads back unchanged).
        ignores_select: Vec<bool>,
        selects_children: Vec<bool>,
        /// The list applies the write, as AppKit does, whatever status it returns.
        applies_child_writes: Vec<bool>,
        selected_children: std::cell::RefCell<Vec<Vec<usize>>>,
        child_writes: std::cell::RefCell<Vec<(usize, usize)>>,
    }

    impl FakeTree {
        fn node(&mut self, role: &'static str, parent: Option<usize>) -> usize {
            self.roles.push(role);
            self.parents.push(parent);
            self.selected.get_mut().push(None);
            self.ignores_select.push(false);
            self.selects_children.push(false);
            self.applies_child_writes.push(true);
            self.selected_children.get_mut().push(vec![]);
            self.roles.len() - 1
        }

        /// An Open panel column: AXList > AXGroup > AXTextField, the item
        /// reporting no AXSelected. Returns (list, group, name).
        fn column(&mut self) -> (usize, usize, usize) {
            let browser = self.node("AXBrowser", None);
            let list = self.node("AXList", Some(browser));
            self.selects_children[list] = true;
            let group = self.node("AXGroup", Some(list));
            self.node("AXImage", Some(group));
            let name = self.node("AXTextField", Some(group));
            (list, group, name)
        }
    }

    impl SelectionTree for FakeTree {
        type Node = usize;
        fn role(&self, node: &usize) -> String {
            self.roles[*node].to_owned()
        }
        fn selected(&self, node: &usize) -> Option<bool> {
            self.selected.borrow()[*node]
        }
        fn select(&self, node: &usize) -> bool {
            if !self.ignores_select[*node] {
                self.selected.borrow_mut()[*node] = Some(true);
            }
            true
        }
        fn parent(&self, node: &usize) -> Option<usize> {
            self.parents[*node]
        }
        fn selects_children(&self, list: &usize) -> bool {
            self.selects_children[*list]
        }
        fn select_child(&self, list: &usize, child: &usize) {
            self.child_writes.borrow_mut().push((*list, *child));
            if self.applies_child_writes[*list] {
                self.selected_children.borrow_mut()[*list] = vec![*child];
            }
        }
        fn child_selected(&self, list: &usize, child: &usize) -> bool {
            self.selected_children.borrow()[*list].contains(child)
        }
    }

    #[test]
    fn a_column_view_item_is_selected_through_its_list() {
        let mut tree = FakeTree::default();
        let (list, group, name) = tree.column();
        assert_eq!(
            select_nearest(&tree, name, SelectionIntent::for_press(false)).as_deref(),
            Some("AXList")
        );
        assert_eq!(tree.selected_children.borrow()[list], vec![group]);
        assert_eq!(*tree.child_writes.borrow(), vec![(list, group)]);
    }

    #[test]
    fn a_failed_press_never_selects_through_a_list() {
        // A button in a column item whose advertised AXPress failed: the
        // fallback after the failed press must not select the item through
        // the column's list and report the press as done.
        let mut tree = FakeTree::default();
        let (list, group, name) = tree.column();
        let button = tree.node("AXButton", Some(group));
        assert_eq!(
            SelectionIntent::for_press(true),
            SelectionIntent::AfterFailedPress
        );
        assert_eq!(
            select_nearest(&tree, button, SelectionIntent::for_press(true)),
            None
        );
        // Nor a name whose advertised press failed.
        assert_eq!(
            select_nearest(&tree, name, SelectionIntent::for_press(true)),
            None
        );
        assert!(tree.child_writes.borrow().is_empty());
        assert!(tree.selected_children.borrow()[list].is_empty());
        // A row that claims a press and refuses it (as Finder rows do) is
        // still selected after the failed press, and so is a cell's row.
        let mut tree = FakeTree::default();
        let list = tree.node("AXList", None);
        tree.selects_children[list] = true;
        let row = tree.node("AXRow", Some(list));
        tree.selected.get_mut()[row] = Some(false);
        let cell = tree.node("AXCell", Some(row));
        assert_eq!(
            select_nearest(&tree, row, SelectionIntent::for_press(true)).as_deref(),
            Some("AXRow")
        );
        tree.selected.get_mut()[row] = Some(false);
        assert_eq!(
            select_nearest(&tree, cell, SelectionIntent::for_press(true)).as_deref(),
            Some("AXRow")
        );
        assert!(tree.child_writes.borrow().is_empty());
    }

    #[test]
    fn a_failed_press_on_a_control_in_a_row_never_selects_the_row() {
        // AXList > AXRow > AXCell > AXButton: the button's advertised press
        // failed. Selecting its row would report the press as done.
        let mut tree = FakeTree::default();
        let list = tree.node("AXList", None);
        tree.selects_children[list] = true;
        let row = tree.node("AXRow", Some(list));
        tree.selected.get_mut()[row] = Some(false);
        let cell = tree.node("AXCell", Some(row));
        let button = tree.node("AXButton", Some(cell));
        let name = tree.node("AXTextField", Some(cell));
        assert_eq!(
            select_nearest(&tree, button, SelectionIntent::for_press(true)),
            None
        );
        // Nor a name that claimed a press and refused it.
        assert_eq!(
            select_nearest(&tree, name, SelectionIntent::for_press(true)),
            None
        );
        // Nor a click on a button that offers no press at all.
        assert_eq!(
            select_nearest(&tree, button, SelectionIntent::for_press(false)),
            None
        );
        assert_eq!(tree.selected.borrow()[row], Some(false));
        assert!(tree.child_writes.borrow().is_empty());
        // A click on the row's name still selects the row.
        assert_eq!(
            select_nearest(&tree, name, SelectionIntent::for_press(false)).as_deref(),
            Some("AXRow")
        );
        assert_eq!(tree.selected.borrow()[row], Some(true));
    }

    #[test]
    fn a_list_that_refuses_its_item_never_selects_an_outer_item() {
        // AXList > AXGroup > AXList > AXGroup > AXTextField, both lists
        // taking AXSelectedChildren. The inner list does not apply the write:
        // the outer list's item must not be selected in its place.
        let mut tree = FakeTree::default();
        let outer = tree.node("AXList", None);
        tree.selects_children[outer] = true;
        let outer_item = tree.node("AXGroup", Some(outer));
        let inner = tree.node("AXList", Some(outer_item));
        tree.selects_children[inner] = true;
        tree.applies_child_writes[inner] = false;
        let inner_item = tree.node("AXGroup", Some(inner));
        let name = tree.node("AXTextField", Some(inner_item));
        assert_eq!(
            select_nearest(&tree, name, SelectionIntent::for_press(false)),
            None
        );
        assert_eq!(*tree.child_writes.borrow(), vec![(inner, inner_item)]);
        assert!(tree.selected_children.borrow()[outer].is_empty());
        // A row in an outline inside an outer item: a row that ignores the
        // write does not hand the click to the outer list either.
        let mut tree = FakeTree::default();
        let outer = tree.node("AXList", None);
        tree.selects_children[outer] = true;
        let outer_item = tree.node("AXGroup", Some(outer));
        let outline = tree.node("AXOutline", Some(outer_item));
        let row = tree.node("AXRow", Some(outline));
        tree.selected.get_mut()[row] = Some(false);
        tree.ignores_select[row] = true;
        let name = tree.node("AXTextField", Some(row));
        assert_eq!(
            select_nearest(&tree, name, SelectionIntent::for_press(false)),
            None
        );
        assert!(tree.child_writes.borrow().is_empty());
        // When the inner list takes the write, its own item is selected.
        let mut tree = FakeTree::default();
        let outer = tree.node("AXList", None);
        tree.selects_children[outer] = true;
        let outer_item = tree.node("AXGroup", Some(outer));
        let inner = tree.node("AXList", Some(outer_item));
        tree.selects_children[inner] = true;
        let inner_item = tree.node("AXGroup", Some(inner));
        let name = tree.node("AXTextField", Some(inner_item));
        assert_eq!(
            select_nearest(&tree, name, SelectionIntent::for_press(false)).as_deref(),
            Some("AXList")
        );
        assert_eq!(*tree.child_writes.borrow(), vec![(inner, inner_item)]);
    }

    #[test]
    fn a_list_write_that_does_not_read_back_selects_nothing() {
        let mut tree = FakeTree::default();
        let (list, _, name) = tree.column();
        tree.applies_child_writes[list] = false;
        assert_eq!(
            select_nearest(&tree, name, SelectionIntent::ClickOnItem),
            None
        );
        // A list that does not take its selection as AXSelectedChildren is
        // not written at all.
        let mut tree = FakeTree::default();
        let (list, _, name) = tree.column();
        tree.selects_children[list] = false;
        assert_eq!(
            select_nearest(&tree, name, SelectionIntent::ClickOnItem),
            None
        );
        assert!(tree.child_writes.borrow().is_empty());
    }

    #[test]
    fn a_row_that_reports_selection_is_selected_before_any_list() {
        // List view (AXRow > AXCell > AXTextField): the row that reports
        // AXSelected is selected, and a list above it stays untouched.
        let mut tree = FakeTree::default();
        let list = tree.node("AXList", None);
        tree.selects_children[list] = true;
        let row = tree.node("AXRow", Some(list));
        tree.selected.get_mut()[row] = Some(false);
        let cell = tree.node("AXCell", Some(row));
        let name = tree.node("AXTextField", Some(cell));
        assert_eq!(
            select_nearest(&tree, name, SelectionIntent::ClickOnItem).as_deref(),
            Some("AXRow")
        );
        assert_eq!(tree.selected.borrow()[row], Some(true));
        assert!(tree.child_writes.borrow().is_empty());
        // A row that ignores the write falls through to its list.
        let mut tree = FakeTree::default();
        let list = tree.node("AXList", None);
        tree.selects_children[list] = true;
        let row = tree.node("AXRow", Some(list));
        tree.selected.get_mut()[row] = Some(false);
        tree.ignores_select[row] = true;
        let name = tree.node("AXTextField", Some(row));
        assert_eq!(
            select_nearest(&tree, name, SelectionIntent::ClickOnItem).as_deref(),
            Some("AXList")
        );
        assert_eq!(tree.selected_children.borrow()[list], vec![row]);
    }

    #[test]
    fn the_walk_stays_within_its_ancestor_bound() {
        let mut tree = FakeTree::default();
        let list = tree.node("AXList", None);
        tree.selects_children[list] = true;
        let mut node = tree.node("AXGroup", Some(list));
        for _ in 0..MAX_SELECTION_ANCESTORS {
            node = tree.node("AXGroup", Some(node));
        }
        assert_eq!(
            select_nearest(&tree, node, SelectionIntent::ClickOnItem),
            None
        );
        assert!(tree.child_writes.borrow().is_empty());
    }
}
