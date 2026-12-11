// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! set_value tool — matches the Swift reference in SetValueTool.swift.
//!
//! Two modes, determined by the element's AXRole:
//!
//! * **AXPopUpButton**: Find the option (a child, or an `AXMenuItem` under the
//!   popup's `AXMenu`) whose AXTitle or AXValue matches `value`
//!   (case-insensitive) and AXPress it.  AppKit and Chromium popups publish
//!   their items only while the menu is open, so the menu is opened for the
//!   selection and closed again.  Safari `<select>` elements are set through
//!   `osascript do JavaScript` instead.
//!
//! * **Everything else**: Write `AXValue` directly (sliders, steppers, native
//!   text fields that expose a settable AXValue).

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::Value;
use std::sync::Arc;

use crate::apps;
use crate::ax::bindings::{
    copy_bool_attr, copy_children, copy_number_attr, copy_string_attr, copy_stringish_attr,
    copy_url_attr, kAXErrorSuccess, perform_action, set_number_attr, set_string_attr,
    AXUIElementRef,
};
use crate::focus_guard;
use crate::window_change_detector::WindowChangeDetector;
use core_foundation::base::CFRelease;

use super::ToolState;

pub struct SetValueTool {
    state: Arc<ToolState>,
}

impl SetValueTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "set_value".into(),
        description: "Set an element's value by `element_token`. A popup button / select dropdown: selects the menu item whose title or value matches `value` (case-insensitive). Safari `<select>` is set through the DOM; AppKit and Chromium popups list items only while open, so the menu is opened, the item pressed and the menu closed again (in the background the user's front window keeps key focus). An unknown value lists the options. Any other element: writes AXValue (sliders, steppers, date pickers, native text fields).\n\
            \n\
            A LibreOffice Calc cell ignores AXValue writes, so set_value on a cell goes to it through the Name Box with keys posted to its window (Cmd+Shift+F5, the address, Return), types the value and Return (an empty value clears the cell), and reads the cell back into cell_value; the app stays in the background. On the Name Box itself the value is a cell address to go to. A value with Tab or Return is refused: one cell takes one entry.\n\
            \n\
            A Finder file name cell (list or icon view, not being edited) is renamed through Finder's scripting interface with Finder left in the background, and the new name is read back from disk; the value is the full new name with its extension. macOS may prompt for Automation consent; with serve --no-automation-prompts, ungranted consent refuses with automation_consent_required. Finder's Get Info `Name` field is refused with `file_name_needs_rename`. For free-form text in web inputs use `type_text_chars`: WebKit ignores AXValue writes.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "required": ["value"],
            "properties": {
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid": { "type": "integer", "description": "Target process ID. Optional with element_token (the token carries the pid)." },
                "window_id": {
                    "type": "integer",
                    "description": "Window ID. Omit with element_token."
                },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "value": {
                    "type": "string",
                    "description": "New value, coerced to the element's type."
                }
            },
            "additionalProperties": false
        }),
        read_only:   false,
        destructive: true,
        idempotent:  true,
        open_world:  true,
    })
}

#[async_trait]
impl Tool for SetValueTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let pid = match super::target_pid(&self.state, &args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let value = match args.require_str("value") {
            Ok(v) => v,
            Err(e) => return e,
        };

        let (element_index, window_id, element_guard) =
            match self.state.snapshots.resolve(pid, &args) {
                Ok(cua_driver_core::element_token::ResolvedElement::None) => {
                    return ToolResult::error(
                        "set_value requires element_token to address the target element.",
                    )
                }
                Ok(cua_driver_core::element_token::ResolvedElement::Element {
                    window_id,
                    element_index,
                    element,
                }) => match u32::try_from(window_id) {
                    Ok(window_id) => (element_index, window_id, element),
                    Err(_) => return ToolResult::error("window_id is out of range for macOS."),
                },
                Err(refusal) => return refusal,
            };

        let element_ptr = element_guard.as_ptr();

        // set_value is an always-background semantic AX mutation. Re-prove
        // that the retained element still belongs to the requested exact
        // window immediately before any cursor or AX work; a cache hit alone
        // is not delivery proof after a window lifecycle or Space change.
        let _mutation_lease = match super::gate_background_window_action(
            pid,
            window_id,
            Some(element_ptr),
            cua_driver_core::background_input::BackgroundAction::AxSemantic,
        )
        .await
        {
            Ok(lease) => lease,
            Err(refusal_result) => return refusal_result,
        };
        if let Some(refusal) =
            super::refuse_if_disabled(pid, window_id, &element_guard, "set_value", false).await
        {
            return refusal;
        }

        // A file's name as Finder lists it takes an AXValue write and reads it
        // back, but the file is never renamed. Refuse before anything moves.
        // Finder's Get Info Name field does the same.
        // In Finder, the file is renamed through Finder's scripting interface
        // instead, with Finder left in the background, and read back from
        // disk.
        let name_guard = element_guard.clone();
        let name_target = tokio::task::spawn_blocking(move || unsafe {
            let element = name_guard.as_ptr() as AXUIElementRef;
            if file_name_cell(element) {
                let finder =
                    crate::apps::bundle_id_for_pid(pid).as_deref() == Some("com.apple.finder");
                match copy_url_attr(element)
                    .as_deref()
                    .and_then(crate::apple_events::file_url_to_path)
                {
                    Some(path) if finder => Some(NameTarget::FinderItem(path)),
                    _ => Some(NameTarget::Refuse(LIST_RENAME_ROUTE)),
                }
            } else if get_info_name_field(pid, element) {
                Some(NameTarget::Refuse(GET_INFO_RENAME_ROUTE))
            } else {
                None
            }
        })
        .await
        .ok()
        .flatten();
        match name_target {
            Some(NameTarget::Refuse(reason)) => {
                return file_name_needs_rename(pid, window_id, reason)
            }
            Some(NameTarget::FinderItem(path)) => {
                let new_name = value.clone();
                let rename_path = path.clone();
                let renamed = tokio::task::spawn_blocking(move || {
                    crate::apple_events::finder_rename(&rename_path, &new_name)
                })
                .await;
                return finder_rename_result(pid, window_id, &path, &value, renamed);
            }
            None => {}
        }

        // A LibreOffice Calc cell ignores the AX write: go to it through the
        // Name Box with keys posted to its window and type the value.
        let calc_guard = element_guard.clone();
        let calc_target = tokio::task::spawn_blocking(move || unsafe {
            super::calc_cell::target_of(pid, calc_guard.as_ptr() as AXUIElementRef)
        })
        .await
        .ok()
        .flatten();
        if let Some(target) = calc_target {
            return calc_set_value(
                &_mutation_lease,
                pid,
                window_id,
                element_index,
                element_guard,
                target,
                value,
            )
            .await;
        }

        let cursor_key = super::cursor_tools::resolve_cursor_key(&args);
        let center_guard = element_guard.clone();
        if let Ok((Some((screen_x, screen_y)), target_rect)) =
            tokio::task::spawn_blocking(move || unsafe {
                let el = center_guard.as_ptr() as AXUIElementRef;
                (
                    crate::ax::bindings::element_screen_center(el),
                    crate::ax::bindings::element_screen_rect(el),
                )
            })
            .await
        {
            crate::cursor::overlay::send_command(
                cursor_key.clone(),
                cursor_overlay::OverlayCommand::PinAbove(window_id as u64),
            );
            crate::cursor::overlay::animate_cursor_to_target(
                cursor_key.clone(),
                screen_x,
                screen_y,
                target_rect,
            )
            .await;
            self.state
                .cursor_registry
                .update_position(&cursor_key, screen_x, screen_y);
        }
        // An AXValue read-back is not ground truth for web content. Chromium,
        // WebKit, and Electron can echo the write through accessibility while
        // the renderer never observes it. Reuse type_text's bounded ancestor
        // check so native browser chrome stays trusted but rendered content is
        // always reported as unverified.
        let ax_echo_surface = super::type_text::target_in_web_area(
            pid,
            Some((element_ptr, Some(element_index))),
            Some(window_id),
        );
        // WebKit (not Chromium or Electron) web content: a field that ignores
        // the write may take it once focused.
        let webkit_field = ax_echo_surface && !super::type_text::is_chromium_embedder(pid);

        // ── Focus-suppression wrap (Swift WindowChangeDetector + FocusGuard) ──
        // AXValue writes on popups / sliders can cause reflex activations
        // in Chromium-based apps; the AXPopUpButton path also AXPresses a
        // child option which can trigger app activation in some setups.
        let prior_front = apps::frontmost_pid();
        let snapshot = WindowChangeDetector::snapshot(prior_front);
        let settle_guard = element_guard.clone();

        let result = focus_guard::with_focus_suppressed(
            Some(pid),
            prior_front,
            "set_value.AXValue",
            || async move {
                tokio::task::spawn_blocking(move || {
                    set_value_blocking(
                        element_guard.as_ptr(),
                        element_index,
                        pid,
                        window_id,
                        &value,
                        ax_echo_surface,
                        webkit_field,
                    )
                })
                .await
            },
        )
        .await;

        // A native text write the read-back confirmed is done once the field
        // holds the value; the result need not wait out the window-change
        // report window for it. Web content's AX echo proves nothing, so it
        // keeps the full wait.
        let changes = match &result {
            Ok(Ok(outcome)) if !ax_echo_surface && outcome.verified == Some(true) => {
                let settled = watch_field_settle(settle_guard, outcome.value.clone());
                snapshot.detect_async_until(settled).await
            }
            _ => {
                drop(settle_guard);
                snapshot.detect_async().await
            }
        };

        match result {
            Ok(Ok(SetValueOutcome {
                refusal: Some(refusal),
                ..
            })) => refusal_result(element_index, refusal),
            Ok(Ok(outcome)) if outcome.not_applied && !ax_echo_surface => {
                let vcl = crate::input::pointer_toolkit::detect(pid)
                    == Some(crate::input::pointer_toolkit::PointerReadingToolkit::Vcl);
                not_applied_result(element_index, vcl)
            }
            Ok(Ok(mut outcome)) => {
                apply_surface_trust(&mut outcome, ax_echo_surface);
                apply_verification_label(&mut outcome);
                let mut msg = outcome.detail;
                msg.push_str(&changes.result_suffix());
                let verified = outcome.verified.unwrap_or(false);
                let mut structured = serde_json::json!({
                    "path": "ax",
                    "verified": verified,
                    "effect": if verified { "confirmed" } else { "unverifiable" },
                });
                if let Some(edited) = outcome.document_edited {
                    structured["document_key_edit_sent"] = serde_json::json!(edited);
                }
                if ax_echo_surface {
                    structured["escalation"] = serde_json::json!({
                        "recommended": "px",
                        "reason": "AXValue read-back is not trusted for web content. Verify \
                                   through the renderer; use browser page tools for a tab or \
                                   manipulate the control through its pixel action."
                    });
                }
                ToolResult::text(msg).with_structured(structured)
            }
            Ok(Err(e)) => ToolResult::error(format!("set_value failed: {e}")),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

// ── LibreOffice Calc cells ───────────────────────────────────────────────────

const CALC_MULTI_ENTRY: &str = "A cell takes one entry: the value has a Tab or Return in it. \
     set_value one cell at a time, or type rows with type_text (Tab and Return move between \
     cells) after going to the first cell.";

/// `set_value` on a Calc cell (or its Name Box) through keys posted to its
/// window: Name Box, address, Return, then the value and Return.
async fn calc_set_value(
    lease: &super::BackgroundMutationLease,
    pid: i32,
    window_id: u32,
    element_index: usize,
    element_guard: crate::ax::snapshot::RetainedElement,
    target: super::calc_cell::CalcTarget,
    value: String,
) -> ToolResult {
    use super::calc_cell::CalcTarget;
    let (address, text) = match &target {
        CalcTarget::NameBox => match super::calc_cell::cell_address(&value) {
            Some(address) => (address, None),
            None => {
                return ToolResult::error(format!(
                    "set_value on the Name Box takes one cell address such as H9; got {value:?}."
                ))
            }
        },
        CalcTarget::Cell { address } => {
            if !super::calc_cell::single_entry(&value) {
                return ToolResult::error(CALC_MULTI_ENTRY);
            }
            (address.clone(), Some(value.clone()))
        }
    };
    if let Err(refusal) = lease
        .gate_again(
            window_id,
            None,
            super::window_keyboard_action(
                cua_driver_core::background_input::BackgroundAction::GenericKey,
            ),
        )
        .await
    {
        return refusal;
    }
    let _key_scope = match super::acquire_key_scope(pid, Some(window_id), false).await {
        Ok(scope) => scope,
        Err(refusal) => return refusal,
    };
    let prior_front = apps::frontmost_pid();
    let snapshot = WindowChangeDetector::snapshot(prior_front);
    let typed_address = address.clone();
    let result = focus_guard::with_focus_suppressed(
        Some(pid),
        prior_front,
        "set_value.calc_cell",
        || async move {
            tokio::task::spawn_blocking(move || {
                super::calc_cell::go_to_and_type(pid, &typed_address, text.as_deref())?;
                Ok::<_, anyhow::Error>(text.map(|text| unsafe {
                    super::calc_cell::read_back(element_guard.as_ptr() as AXUIElementRef, &text)
                }))
            })
            .await
        },
    )
    .await;
    let changes = super::finish_window_observation(snapshot).await;
    let shown = match result {
        Ok(Ok(shown)) => shown,
        Ok(Err(error)) => {
            let message = format!(
                "set_value on Calc {address} did not complete: {error}. Read the window before \
                 retrying."
            );
            return ToolResult::error(&message).with_structured(serde_json::json!({
                "code": "delivery_failed",
                "message": message,
                "path": "keys",
                "cell": address,
                "effect": "unverifiable",
            }));
        }
        Err(error) => return ToolResult::error(format!("Task error: {error}")),
    };
    let (verified, detail) = match (&target, &shown) {
        (CalcTarget::NameBox, _) => (true, format!("✅ Went to {address} through the Name Box.")),
        (CalcTarget::Cell { .. }, Some(Some(shown))) => {
            super::calc_cell::cell_outcome(&address, element_index, &value, shown)
        }
        (CalcTarget::Cell { .. }, _) => (
            false,
            format!(
                "📨 Typed {value:?} into {address} [{element_index}] through the Name Box and \
                 keys, but the cell could not be read back. Read the window before relying on it."
            ),
        ),
    };
    let mut structured = serde_json::json!({
        "path": "keys",
        "cell": address,
        "verified": verified,
        "effect": if verified { "confirmed" } else { "unverifiable" },
    });
    if let Some(Some(shown)) = shown {
        structured["cell_value"] = serde_json::json!(shown);
    }
    changes.add_window_identity(&mut structured);
    ToolResult::text(format!("{detail}{}", changes.result_suffix()))
        .with_structured(structured)
        .with_action_record(calc_cell_record(verified))
}

fn calc_cell_record(verified: bool) -> cua_driver_core::action_record::ActionExecutionRecord {
    use cua_driver_core::action_record::{
        ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
        EvidenceKind, RequestedDelivery,
    };
    let effect = if verified {
        ActionEffect::Confirmed
    } else {
        ActionEffect::Unverifiable
    };
    let mut record = ActionExecutionRecord::builder(
        effect,
        ActionTransport::MacosCgEventPid,
        RequestedDelivery::Background,
    )
    .actual_delivery(ActualDelivery::Background);
    if verified {
        record = record.evidence(ActionEvidence {
            kind: EvidenceKind::AccessibilityReadback,
            detail: "the Name Box shows the address and the cell reads the value".into(),
        });
    }
    record.build().expect("calc cell record is valid")
}

// ── File name cells ──────────────────────────────────────────────────────────

const FILE_NAME_NEEDS_RENAME: &str = "file_name_needs_rename";

/// Whether `element` is a file's name as a list shows it (Finder's list and
/// icon views): a text field that names a file and is not being edited.
/// Finder's inline rename editor is focused, so it stays writable.
unsafe fn file_name_cell(element: AXUIElementRef) -> bool {
    copy_string_attr(element, "AXRole").as_deref() == Some("AXTextField")
        && is_file_name_cell(
            copy_string_attr(element, "AXFilename").as_deref(),
            copy_url_attr(element).as_deref(),
            copy_bool_attr(element, "AXFocused"),
        )
}

fn is_file_name_cell(filename: Option<&str>, url: Option<&str>, focused: Option<bool>) -> bool {
    filename.is_some_and(|name| !name.is_empty())
        && url.is_some_and(|url| url.starts_with("file://"))
        && focused != Some(true)
}

/// Whether `element` is the Name & Extension field of Finder's Get Info
/// window. It names no file through AXFilename or AXURL, so `file_name_cell`
/// misses it, yet an AXValue write there renames nothing either.
unsafe fn get_info_name_field(pid: i32, element: AXUIElementRef) -> bool {
    is_get_info_name_field(
        crate::apps::bundle_id_for_pid(pid).as_deref(),
        copy_string_attr(element, "AXRole").as_deref(),
        copy_string_attr(element, "AXIdentifier").as_deref(),
        copy_bool_attr(element, "AXFocused"),
    )
}

fn is_get_info_name_field(
    bundle_id: Option<&str>,
    role: Option<&str>,
    identifier: Option<&str>,
    focused: Option<bool>,
) -> bool {
    bundle_id == Some("com.apple.finder")
        && role == Some("AXTextField")
        && identifier == Some("Name")
        && focused != Some(true)
}

/// What a write to a file-name element turns into.
enum NameTarget {
    /// A Finder item at this path: rename it through Finder.
    FinderItem(std::path::PathBuf),
    /// Refuse with this route.
    Refuse(&'static str),
}

/// A rename read back from disk: the new name is listed, the old one gone.
fn rename_record() -> cua_driver_core::action_record::ActionExecutionRecord {
    use cua_driver_core::action_record::{
        ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
        EvidenceKind, RequestedDelivery,
    };
    ActionExecutionRecord::builder(
        ActionEffect::Confirmed,
        ActionTransport::MacosAppleEvent,
        RequestedDelivery::Background,
    )
    .actual_delivery(ActualDelivery::Background)
    .evidence(ActionEvidence {
        kind: EvidenceKind::ValueReadback,
        detail: "The folder on disk lists the new name and not the old one".into(),
    })
    .build()
    .expect("rename record is valid")
}

fn finder_rename_result(
    pid: i32,
    window_id: u32,
    path: &std::path::Path,
    new_name: &str,
    renamed: Result<
        Result<std::path::PathBuf, crate::apple_events::ScriptRefusal>,
        tokio::task::JoinError,
    >,
) -> ToolResult {
    let old_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match renamed {
        Ok(Ok(new_path)) => ToolResult::text(format!(
            "✅ Renamed \"{old_name}\" to \"{new_name}\" through Finder's scripting interface, \
             with Finder left in the background (not activated). Verified on disk: {} exists \
             and the old name is gone. Take a fresh get_window_state before addressing the \
             item again.",
            new_path.display()
        ))
        .with_structured(serde_json::json!({
            "path": "apple_events",
            "verified": true,
            "effect": "confirmed",
            "renamed_from": path.display().to_string(),
            "renamed_to": new_path.display().to_string(),
        }))
        .with_action_record(rename_record()),
        Ok(Err(refusal)) => {
            let code = if refusal.code == "automation_consent_required" {
                refusal.code
            } else {
                FILE_NAME_NEEDS_RENAME
            };
            ToolResult::error(format!(
                "set_value refused ({code}): renaming \"{old_name}\" through \
             Finder did not complete ({}: {}). The file keeps its name; nothing else was sent.",
                refusal.code, refusal.reason
            ))
            .with_structured(serde_json::json!({
                "code": code,
                "effect": "refused",
                "path": "apple_events",
                "pid": pid,
                "window_id": window_id,
                "reason": refusal.reason,
                "cause": refusal.code,
            }))
        }
        Err(error) => ToolResult::error(format!("set_value rename task failed: {error}")),
    }
}

const LIST_RENAME_ROUTE: &str = "This is a file's name as the list shows it. Writing its AXValue \
    changes only what the list shows, never the file, so nothing was written. To rename the \
    file: click this element to select the item, then with Finder frontmost send press_key \
    return, hotkey cmd+a (Finder selects the name without its extension), type_text the full \
    new name, and press_key return, each with scope:\"desktop\". Then check the new name in a \
    fresh get_window_state.";

const GET_INFO_RENAME_ROUTE: &str = "This is the Name & Extension field of Finder's Get Info \
    window. Writing its AXValue changes only what the field shows, never the file, so nothing \
    was written. To rename the file in the background, call set_value with the new name on the \
    file's name cell in a Finder window that lists it. Otherwise take a fresh get_window_state \
    of this window and click the field's centre in its screenshot pixels (pass its capture_id), then hotkey cmd+a, type_text \
    the full new name with its extension, and press_key return, each with \
    delivery_mode:\"foreground\" on this window. A changed extension makes Finder ask for \
    confirmation in a dialog first. Then check the new name in a fresh listing of the folder; \
    this window's title changes with it.";

fn file_name_needs_rename(pid: i32, window_id: u32, reason: &str) -> ToolResult {
    ToolResult::error(format!(
        "set_value refused ({FILE_NAME_NEEDS_RENAME}): {reason}"
    ))
    .with_structured(serde_json::json!({
        "code": FILE_NAME_NEEDS_RENAME,
        "effect": "refused",
        "path": "ax",
        "pid": pid,
        "window_id": window_id,
        "reason": reason,
    }))
}

// ── Blocking implementation (runs on spawn_blocking thread) ─────────────────

/// Outcome of a `set_value` write.
///
/// `verified` is `None` for paths that do not perform a value read-back (the
/// AXPopUpButton path drives menu items rather than writing AXValue), and
/// `Some(false)` when a read-back ran but could not confirm the write. A
/// successful `AXUIElementSetAttributeValue` return code is not by itself
/// evidence that the value landed: web content behind an AXWebArea accepts the
/// write and echoes it back through AXValue while the renderer never observes
/// it — the same trap `type_text` already documents.
struct SetValueOutcome {
    detail: String,
    /// The field's value as read back after the write, when readable.
    value: Option<String>,
    verified: Option<bool>,
    /// `Some(false)` when the element already held the requested value, so the
    /// write was a no-op. Lets callers distinguish "idempotent" from "applied".
    changed: Option<bool>,
    /// The read-back still showed the old value after a short settle: the app
    /// took the accessibility write but did not apply it.
    not_applied: bool,
    /// The document's edited mark after the write; `None` outside a
    /// document or when the value did not move.
    document_edited: Option<bool>,
    /// Why the write is refused rather than reported.
    refusal: Option<Refusal>,
}

/// A write that ran but must be refused, with what the control holds now.
#[derive(Debug, PartialEq)]
enum Refusal {
    /// The control did not take the value and read empty after the write (a
    /// web number field given text that is not a number). `restored` when
    /// the value it held before was written back.
    Rejected { restored: bool },
    /// The control kept its value, and the value lies outside its range, so
    /// it was not stepped either. Nothing changed.
    OutOfRange { min: f64, max: f64 },
    /// The control kept its value, and stepping it toward the value stopped
    /// short, leaving it at `now`.
    SteppedShort { now: String },
}

fn apply_surface_trust(outcome: &mut SetValueOutcome, ax_echo_surface: bool) {
    if ax_echo_surface && outcome.verified == Some(true) {
        outcome.verified = Some(false);
        outcome.changed = None;
        outcome.detail.push_str(
            " AXValue read-back is not trusted for web content; verify the \
             renderer via screenshot or use the browser page tools.",
        );
    }
}

fn apply_verification_label(outcome: &mut SetValueOutcome) {
    if outcome.verified != Some(true) {
        if let Some(rest) = outcome.detail.strip_prefix("✅ Set") {
            outcome.detail = format!("📨 Sent (unverified){rest}");
        }
    }
}

fn set_value_blocking(
    element_ptr: usize,
    element_index: usize,
    pid: i32,
    window_id: u32,
    value: &str,
    web: bool,
    webkit_field: bool,
) -> anyhow::Result<SetValueOutcome> {
    let element = element_ptr as AXUIElementRef;

    let role = unsafe { copy_string_attr(element, "AXRole") }.unwrap_or_default();

    if role == "AXPopUpButton" {
        let element_title = unsafe { copy_string_attr(element, "AXTitle") }.unwrap_or_default();
        let subject = format!("AXPopUpButton [{element_index}] \"{element_title}\"");
        // Menu-item selection, not an AXValue write — no read-back to report.
        select_popup_option(
            element,
            element_index,
            pid,
            window_id,
            value,
            &element_title,
            &subject,
        )
        .map(|detail| SetValueOutcome {
            detail,
            value: None,
            verified: None,
            changed: None,
            not_applied: false,
            document_edited: None,
            refusal: None,
        })
    } else {
        // Default path: write AXValue directly. Numeric controls (AXSlider /
        // AXStepper) reject a CFString with -25201 and need a CFNumber; text
        // fields take a CFString. A native control tries numeric first when the
        // value parses as a number, then falls back to a string write.
        // Numeric target carried through so we can step toward it if the
        // direct writes are rejected (SwiftUI AXSlider rejects every AXValue
        // write with -25200 yet exposes a readable AXValue + increment/decrement
        // actions).
        // A text field takes text even when it reads as a number (a card's
        // CVC "312"): Chrome accepts a CFNumber write to a web text field
        // with success and ignores it, so the string write never ran.
        let numeric_target = if takes_text(&role) {
            None
        } else {
            value.trim().parse::<f64>().ok()
        };
        // Web content's number and range inputs take their value as text. A
        // CFNumber written to a number field (Chrome's AXIncrementor) is
        // taken with success and empties the field, and text with spaces
        // around a number does too, so a number goes in as its trimmed text.
        let number_first = numeric_target.is_some() && !web;
        let written = if numeric_target.is_some() {
            value.trim()
        } else {
            value
        };
        // Read the value before writing so an unchanged field can be reported as
        // idempotent rather than silently indistinguishable from a fresh write.
        unsafe { crate::ax::enablement::flush_pending_web_updates_for_element(pid, element) };
        let before = read_value(element);
        // Whether the value went in as a CFNumber, which some controls accept
        // with success and ignore (Chrome's web fields).
        let mut wrote_number = false;
        let err = match numeric_target {
            Some(n) if number_first => {
                let e = unsafe { set_number_attr(element, "AXValue", n) };
                if e == kAXErrorSuccess {
                    wrote_number = true;
                    e
                } else {
                    unsafe { set_string_attr(element, "AXValue", written) }
                }
            }
            Some(n) => {
                let e = unsafe { set_string_attr(element, "AXValue", written) };
                if e == kAXErrorSuccess {
                    e
                } else {
                    let e = unsafe { set_number_attr(element, "AXValue", n) };
                    wrote_number = e == kAXErrorSuccess;
                    e
                }
            }
            None => unsafe { set_string_attr(element, "AXValue", written) },
        };
        if err == kAXErrorSuccess {
            let secure = unsafe { copy_string_attr(element, "AXSubrole") }.as_deref()
                == Some("AXSecureTextField");
            // Some apps apply the write a moment later; give it a short
            // settle before calling it not applied.
            let read_back = || {
                let classify = || {
                    // Chromium sends a hidden page's changes to the browser
                    // only when asked (see `flush_pending_web_updates`).
                    unsafe {
                        crate::ax::enablement::flush_pending_web_updates_for_element(pid, element)
                    };
                    classify_write(
                        before.as_deref(),
                        read_value(element).as_deref(),
                        value,
                        numeric_target.is_some(),
                    )
                };
                let mut outcome = classify();
                if !secure && write_not_applied(outcome.0, outcome.1) {
                    holds_soon(|| {
                        outcome = classify();
                        !write_not_applied(outcome.0, outcome.1)
                    });
                }
                outcome
            };
            let (mut verified, mut changed) = read_back();
            // A number the control took with success but did not show, or
            // showed as something else (a web number or range input in
            // Chrome empties), is written again as text.
            if wrote_number
                && verified != Some(true)
                && unsafe { set_string_attr(element, "AXValue", written) } == kAXErrorSuccess
            {
                (verified, changed) = read_back();
            }
            // WebKit form fields ignore an AXValue write while they are not
            // the page's focused element and accept it once they are. Focus
            // moves inside the app only; the app is not activated or raised.
            let mut focused_retry = false;
            if webkit_field && !secure && write_not_applied(verified, changed) {
                let focused =
                    unsafe { crate::ax::bindings::set_bool_attr_true(element, "AXFocused") };
                if focused == kAXErrorSuccess
                    && unsafe { set_string_attr(element, "AXValue", written) } == kAXErrorSuccess
                {
                    focused_retry = true;
                    (verified, changed) = read_back();
                }
            }
            // A control that took the write with success and kept its value
            // (Chrome's range input ignores AXValue writes of either kind) is
            // stepped there with its increment and decrement actions.
            let mut stepped = false;
            if let Some(target) = numeric_target {
                if write_not_applied(verified, changed) {
                    match step_or_refuse(element, target, before.as_deref()) {
                        Stepping::Reached => {
                            stepped = true;
                            (verified, changed) = read_back();
                        }
                        Stepping::Refused(refusal) => return Ok(refused(refusal)),
                        Stepping::Unmoved => {}
                    }
                }
            }
            // A control that reads empty after a value it did not take was
            // emptied by the write: put back what it held, and say so rather
            // than report a write that lost the field's value.
            if !secure
                && verified == Some(false)
                && left_empty(&role, value, read_value(element).as_deref())
            {
                let restored = match before.as_deref() {
                    Some(previous) if !previous.trim().is_empty() => {
                        // A native control took its number as a number.
                        let err = match previous.trim().parse::<f64>() {
                            Ok(n) if !web => unsafe { set_number_attr(element, "AXValue", n) },
                            _ => unsafe { set_string_attr(element, "AXValue", previous) },
                        };
                        // Chrome may show it a moment later.
                        let back = || {
                            classify_write(None, read_value(element).as_deref(), previous, true).0
                                == Some(true)
                        };
                        err == kAXErrorSuccess && (back() || holds_soon(back))
                    }
                    _ => false,
                };
                return Ok(SetValueOutcome {
                    detail: String::new(),
                    value: None,
                    verified: Some(false),
                    changed: None,
                    not_applied: true,
                    document_edited: None,
                    refusal: Some(Refusal::Rejected { restored }),
                });
            }
            // A native combo box shows the text as written, but its app acts
            // on it (runs the box's action, takes it as the chosen item) only
            // once it is confirmed, as Return in the box does.
            let confirmed = confirms_combo_box(&role, web, verified, changed)
                && unsafe { crate::ax::bindings::copy_action_names(element) }
                    .iter()
                    .any(|action| action == "AXConfirm")
                && unsafe { perform_action(element, "AXConfirm") } == kAXErrorSuccess;
            let suffix = match (verified, changed) {
                (Some(true), Some(false)) => " Value already matched; write was idempotent.",
                (Some(true), _) => "",
                (Some(false), _) => " Read-back did not confirm the value; verify via screenshot.",
                (None, _) => " Value is not readable through AX; could not confirm.",
            };
            // An AX write bypasses NSTextView's edit model, so a document is
            // not marked edited and would never save the new text (DS-07).
            // Only text: marking sends the app keystrokes, which a native
            // slider, stepper or checkbox (a number value) must not receive.
            let text_value = unsafe { copy_string_attr(element, "AXValue") }.is_some();
            let document = if changed == Some(true) && text_value {
                unsafe { crate::document_edit::ensure_marked_after_ax_write(pid, element, true) }
            } else {
                crate::document_edit::DocumentEdited::NotADocument
            };
            Ok(SetValueOutcome {
                detail: format!(
                    "✅ Set AXValue on [{element_index}] {role}{}.{suffix}{}{}",
                    if stepped {
                        " via AXIncrement/AXDecrement stepping"
                    } else if focused_retry {
                        " after focusing it (the first write was not applied)"
                    } else {
                        ""
                    },
                    if confirmed {
                        " Confirmed it with AXConfirm, as Return would."
                    } else {
                        ""
                    },
                    document.note()
                ),
                // The text the field holds, for the settle watch (which reads
                // the same attribute); a number reads as none.
                value: unsafe { copy_string_attr(element, "AXValue") },
                verified,
                changed,
                // A secure text field reads back empty or masked, so its
                // read-back proves nothing either way.
                not_applied: !secure && write_not_applied(verified, changed),
                document_edited: document.structured(),
                refusal: None,
            })
        } else if let Some(target) = numeric_target {
            // Both direct writes failed for a numeric target — fall back to
            // stepping the control via AXIncrement / AXDecrement actions.
            match step_or_refuse(element, target, before.as_deref()) {
                Stepping::Refused(refusal) => return Ok(refused(refusal)),
                Stepping::Unmoved => {
                    anyhow::bail!("AXUIElementSetAttributeValue(AXValue) failed with error {err}")
                }
                Stepping::Reached => {}
            }
            let after = read_value(element);
            let (verified, changed) =
                classify_write(before.as_deref(), after.as_deref(), value, true);
            Ok(SetValueOutcome {
                detail: format!(
                    "✅ Set AXValue on [{element_index}] {role} via AXIncrement/AXDecrement stepping."
                ),
                value: unsafe { copy_string_attr(element, "AXValue") },
                verified,
                changed,
                not_applied: false,
                document_edited: None,
                refusal: None,
            })
        } else {
            anyhow::bail!("AXUIElementSetAttributeValue(AXValue) failed with error {err}")
        }
    }
}

/// An element's AXValue as text: a CFString as-is, a CFNumber (a native
/// slider's or stepper's value) as its number, so a numeric write reads back.
fn read_value(element: AXUIElementRef) -> Option<String> {
    let value = unsafe { copy_stringish_attr(element, "AXValue") }?.state_value;
    // A number that is not finite (a slider that reads NaN) says nothing
    // about where the control is: it is unreadable, not a value that two
    // reads can compare equal or unequal. Text that reads "NaN" is text.
    if not_a_finite_number(&value) && unsafe { copy_string_attr(element, "AXValue") }.is_none() {
        return None;
    }
    Some(value)
}

/// Whether a value read as a number is NaN or infinite.
fn not_a_finite_number(value: &str) -> bool {
    value.trim().parse::<f64>().is_ok_and(|n| !n.is_finite())
}

/// Roles whose AXValue is text, written as a CFString whatever it reads like.
fn takes_text(role: &str) -> bool {
    matches!(
        role,
        "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField" | "AXSecureTextField"
    )
}

/// Whether a write is followed by `AXConfirm`: a native (not web) combo box
/// whose new value the read-back shows.
fn confirms_combo_box(
    role: &str,
    web: bool,
    verified: Option<bool>,
    changed: Option<bool>,
) -> bool {
    role == "AXComboBox" && !web && verified == Some(true) && changed == Some(true)
}

/// Whether a write of `requested` left a control that holds a number or a
/// setting (not text) reading empty: the control refused the value and the
/// write emptied it. A text field may legitimately read empty, and an
/// unreadable value says nothing.
fn left_empty(role: &str, requested: &str, after: Option<&str>) -> bool {
    !takes_text(role)
        && !requested.trim().is_empty()
        && after.is_some_and(|after| after.trim().is_empty())
}

fn refused(refusal: Refusal) -> SetValueOutcome {
    SetValueOutcome {
        detail: String::new(),
        value: None,
        verified: Some(false),
        changed: None,
        not_applied: true,
        document_edited: None,
        refusal: Some(refusal),
    }
}

/// The result of a write that ran but is refused. `write_not_applied` always
/// means the control holds what it held before: nothing changed.
/// The message never repeats the value: it may be a secret, such as a PIN in a
/// number field.
fn refusal_result(element_index: usize, refusal: Refusal) -> ToolResult {
    let (message, code, effect) = match refusal {
        Refusal::Rejected { restored: true } => (
            format!(
                "set_value did not take: element [{element_index}] refused the value and read \
                 empty after the write. Its previous value was put back, so nothing changed. \
                 Give it a value it accepts (a number field takes a plain number such as 42 or \
                 7.5)."
            ),
            "write_not_applied",
            "not_applied",
        ),
        Refusal::Rejected { restored: false } => (
            format!(
                "set_value did not take: element [{element_index}] refused the value and read \
                 empty after the write. It is now empty. Give it a value it accepts (a number \
                 field takes a plain number such as 42 or 7.5)."
            ),
            "write_cleared",
            "cleared",
        ),
        Refusal::OutOfRange { min, max } => (
            format!(
                "set_value did not take: the value is outside the range of element \
                 [{element_index}] ({min} to {max}), so nothing changed. Give it a value in \
                 that range."
            ),
            "write_not_applied",
            "not_applied",
        ),
        Refusal::SteppedShort { now } => (
            format!(
                "set_value did not reach the value: element [{element_index}] took no direct \
                 value write, so it was stepped toward the value with its increment and \
                 decrement actions, and it stopped short. It now reads {now}, not the value it \
                 had before."
            ),
            "value_not_reached",
            "partial",
        ),
    };
    ToolResult::error(message).with_structured(serde_json::json!({
        "code": code,
        "path": "ax",
        "verified": false,
        "effect": effect,
    }))
}

enum Stepping {
    /// The control reached the value.
    Reached,
    /// The control did not move.
    Unmoved,
    Refused(Refusal),
}

/// Step a control that kept its value toward `target`, refusing up front a
/// value outside the range it reports, and reporting where it stopped when
/// it moved but did not get there.
fn step_or_refuse(element: AXUIElementRef, target: f64, before: Option<&str>) -> Stepping {
    let min = unsafe { copy_number_attr(element, "AXMinValue") };
    let max = unsafe { copy_number_attr(element, "AXMaxValue") };
    if let Some((min, max)) = outside_range(target, min, max) {
        return Stepping::Refused(Refusal::OutOfRange { min, max });
    }
    if step_to_value(element, target) {
        return Stepping::Reached;
    }
    match read_value(element) {
        Some(now) if moved(before, &now) => Stepping::Refused(Refusal::SteppedShort { now }),
        _ => Stepping::Unmoved,
    }
}

/// The range `target` lies outside of, when the control reports a real one
/// (Chrome reports 0 to 0 for a number field without limits).
fn outside_range(target: f64, min: Option<f64>, max: Option<f64>) -> Option<(f64, f64)> {
    match (min, max) {
        (Some(min), Some(max)) if min < max && (target < min || target > max) => Some((min, max)),
        _ => None,
    }
}

/// Whether a control that read `before` reads something else `now`.
fn moved(before: Option<&str>, now: &str) -> bool {
    before.is_some_and(|before| classify_write(None, Some(now), before, true).0 != Some(true))
}

/// How long an unchanged value is re-read before it counts as not applied,
/// and how often. Chrome shows a write a few milliseconds later; polling
/// returns as soon as it does instead of sleeping a fixed 100 ms.
const NOT_APPLIED_SETTLE: std::time::Duration = std::time::Duration::from_millis(300);
const NOT_APPLIED_POLL: std::time::Duration = std::time::Duration::from_millis(15);

/// Re-check `holds` every [`NOT_APPLIED_POLL`] until it does or
/// [`NOT_APPLIED_SETTLE`] passes. The first check comes after one poll.
fn holds_soon(mut holds: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + NOT_APPLIED_SETTLE;
    while std::time::Instant::now() < deadline {
        crate::timing::sleep(NOT_APPLIED_POLL);
        if holds() {
            return true;
        }
    }
    false
}

/// How long a written field must keep its read-back value before the result
/// returns without waiting out the window-change report window.
const FIELD_QUIET: std::time::Duration = std::time::Duration::from_millis(150);

/// Whether a written field has settled: it has held the value its read-back
/// confirmed for [`FIELD_QUIET`] since the write. A field that reads anything
/// else even once (a later change, a rejection, an unreadable or lost element)
/// never settles, and the result waits the usual report window instead.
struct FieldSettle {
    expected: Option<String>,
    written_at: std::time::Instant,
}

impl FieldSettle {
    fn new(expected: Option<String>, written_at: std::time::Instant) -> Self {
        Self {
            expected,
            written_at,
        }
    }

    /// False once a read has ruled settling out.
    fn can_settle(&self) -> bool {
        self.expected.is_some()
    }

    /// Record one read of the field at `now`; true once it has settled.
    fn observe(&mut self, now: std::time::Instant, current: Option<&str>) -> bool {
        if self.expected.is_none() || current != self.expected.as_deref() {
            self.expected = None;
            return false;
        }
        now.duration_since(self.written_at) >= FIELD_QUIET
    }
}

/// Watch a written field on its own thread and return a check that is true
/// once it has settled. The detector's poll loop only reads the flag, so an
/// app that stops answering accessibility calls stalls this thread, never the
/// window-change watch or its focus-steal lease. The thread ends when the
/// field settles or reads anything else, or when the detector drops the check.
fn watch_field_settle(
    element: crate::ax::snapshot::RetainedElement,
    expected: Option<String>,
) -> impl FnMut() -> bool + Send + 'static {
    use std::sync::atomic::{AtomicBool, Ordering};
    let settled = Arc::new(AtomicBool::new(false));
    let flag = Arc::downgrade(&settled);
    let mut settle = FieldSettle::new(expected, std::time::Instant::now());
    let _ = std::thread::Builder::new()
        .name("cua-field-settle".into())
        .spawn(move || loop {
            crate::timing::sleep(FIELD_POLL);
            if flag.strong_count() == 0 {
                return;
            }
            let current =
                unsafe { copy_string_attr(element.as_ptr() as AXUIElementRef, "AXValue") };
            let done = settle.observe(std::time::Instant::now(), current.as_deref());
            match flag.upgrade() {
                Some(flag) if done => return flag.store(true, Ordering::Release),
                Some(_) if settle.can_settle() => {}
                _ => return,
            }
        });
    move || settled.load(Ordering::Acquire)
}

/// How often [`watch_field_settle`] re-reads the field.
const FIELD_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// The read-back did not match and the value did not move: the app accepted
/// the accessibility write (LibreOffice Calc cells do) but did not apply it.
fn write_not_applied(verified: Option<bool>, changed: Option<bool>) -> bool {
    verified == Some(false) && changed == Some(false)
}

/// The refusal for a write the app did not apply. Nothing changed, so a
/// script must stop here instead of carrying on as if it had.
fn not_applied_result(element_index: usize, vcl: bool) -> ToolResult {
    let route = if vcl {
        "LibreOffice ignores accessibility value writes and background pointer input, \
         but takes keys posted to its window: pass window_id, go to the cell with the \
         Name Box (hotkey cmd+shift+f5, then the address and return), then type_text the \
         value and return."
    } else {
        "Try the control's own input route instead: click it, then type_text, or use a \
         keyboard shortcut. If that needs the window in front, bring_to_front only if the \
         user allows it."
    };
    ToolResult::error(format!(
        "set_value did not take: element [{element_index}] still shows its old value after \
         the write. The app accepted the accessibility write but did not apply it, so nothing \
         changed. {route}"
    ))
    .with_structured(serde_json::json!({
        "code": "write_not_applied",
        "path": "ax",
        "verified": false,
        "effect": "not_applied",
    }))
}

/// Decide what a post-write AXValue read proves.
///
/// Returns `(verified, changed)`:
/// - `verified = None` when AXValue is not readable at all, so the write can be
///   neither confirmed nor denied.
/// - `verified = Some(true)` when the read-back equals the requested value.
///   Numeric controls are compared numerically so `"25"` matches a slider that
///   reports `"25.0"`.
/// - `changed = Some(false)` when the read-back equals what was there before,
///   i.e. the element's value did not move. Combined with `verified` this
///   separates "already had the requested value" (verified + unchanged) from
///   "the write did not take" (unverified + unchanged).
fn classify_write(
    before: Option<&str>,
    after: Option<&str>,
    requested: &str,
    numeric: bool,
) -> (Option<bool>, Option<bool>) {
    let Some(after) = after else {
        return (None, None);
    };
    let matches = |observed: &str, expected: &str| -> bool {
        if observed == expected {
            return true;
        }
        if !numeric {
            return false;
        }
        match (
            observed.trim().parse::<f64>(),
            expected.trim().parse::<f64>(),
        ) {
            (Ok(a), Ok(b)) => {
                let scale = a.abs().max(b.abs()).max(1.0);
                (a - b).abs() <= 1e-9 * scale
            }
            _ => false,
        }
    };
    let verified = matches(after, requested);
    let changed = before.map(|before| !matches(after, before));
    (Some(verified), changed)
}

// ── AXIncrement / AXDecrement stepping fallback ──────────────────────────────

/// How long one AXIncrement or AXDecrement may take to show in AXValue.
const STEP_SETTLE: std::time::Duration = std::time::Duration::from_millis(250);

/// Step a numeric control toward `target` using its `AXIncrement` /
/// `AXDecrement` actions. Used only when direct `AXValue` writes are rejected
/// (notably SwiftUI's `AXSlider`, which exposes a readable-but-unsettable
/// `AXValue` plus increment/decrement actions).
///
/// Returns `true` once the control's value lands within half of the last
/// observed step of `target`, `false` if it can't be read or can't be moved.
fn step_to_value(element: AXUIElementRef, target: f64) -> bool {
    // Can't target precisely without feedback — bail if AXValue is unreadable.
    let mut current = match unsafe { copy_number_attr(element, "AXValue") } {
        Some(v) if v.is_finite() => v,
        _ => return false,
    };

    // Half of the last observed step. Start near-zero so we never declare the
    // target "reached" before performing (and observing) a real
    // AXIncrement/AXDecrement — otherwise a slider at 0.0 targeting 0.5 would
    // report success without ever moving. The radius widens only after we learn
    // the control's actual step size from an observed value change.
    let mut step_radius = f64::EPSILON;

    // Hard cap to prevent runaway on a control that never quite converges.
    for _ in 0..500 {
        if (current - target).abs() <= step_radius {
            return true;
        }

        let action = if current < target {
            "AXIncrement"
        } else {
            "AXDecrement"
        };
        let _ = unsafe { perform_action(element, action) };

        // Chrome shows a web range input's new value a moment after the
        // action, so give each step a short while to show.
        let deadline = std::time::Instant::now() + STEP_SETTLE;
        let next = loop {
            // A value that stops reading as a finite number cannot be steered
            // by: NaN never equals the last value, so it would look like a
            // step every time and run the control to its end.
            let next = match unsafe { copy_number_attr(element, "AXValue") } {
                Some(v) if v.is_finite() => v,
                _ => return false,
            };
            if next != current || std::time::Instant::now() >= deadline {
                break next;
            }
            crate::timing::sleep(std::time::Duration::from_millis(10));
        };

        // The action didn't move the value — the control can't be stepped (or
        // has hit a min/max bound short of target). Stop to avoid looping.
        if next == current {
            return false;
        }

        // Refine the stop threshold to half of the actual step the control took.
        let step = (next - current).abs();
        if step > 0.0 {
            step_radius = step / 2.0;
        }
        current = next;
    }

    // Exhausted the iteration cap without converging.
    (current - target).abs() <= step_radius
}

// ── AXPopUpButton path ───────────────────────────────────────────────────────

/// How long to wait for a popup's menu to publish its items after AXPress.
const POPUP_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2500);
/// Consecutive unchanged polls that mean the menu has finished filling in.
const POPUP_STABLE_POLLS: u32 = 3;
/// How long a dismissed menu may take to close, after `AXCancel` and again
/// after Escape.
const POPUP_CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);
const POPUP_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);
/// AX messaging timeout while opening the menu. The target app enters its
/// menu-tracking loop inside the AXPress, so the call would otherwise block
/// for the full default timeout (~1.5 s) with the menu already open.
const POPUP_PRESS_TIMEOUT_SECONDS: f32 = 0.5;

/// One selectable entry of a popup: the retained AX element plus the title
/// and value it reports.
struct PopupOption {
    element: AXUIElementRef,
    title: String,
    value: String,
    /// Read from a menu found open outside the button (see
    /// [`anchored_open_menu`]) rather than from the button's own children.
    outside: bool,
}

/// Release every retained option.
fn release_options(options: &[PopupOption]) {
    for option in options {
        unsafe { CFRelease(option.element as _) };
    }
}

/// The popup's options as AX exposes them: its direct children, or, when a
/// child is an `AXMenu` (AppKit `NSPopUpButton`, Chromium `<select>`), that
/// menu's `AXMenuItem` children, or else the items of the menu it has open
/// elsewhere (see [`anchored_open_menu`]). Menus without items yield nothing,
/// so an unopened popup reads as empty instead of as one untitled option.
fn popup_options(popup: AXUIElementRef, pid: i32) -> Vec<PopupOption> {
    let mut options = Vec::new();
    for child in unsafe { copy_children(popup) } {
        let role = unsafe { copy_string_attr(child, "AXRole") }.unwrap_or_default();
        if role == "AXMenu" {
            for item in unsafe { copy_children(child) } {
                options.push(describe_option(item));
            }
            unsafe { CFRelease(child as _) };
        } else {
            options.push(describe_option(child));
        }
    }
    options.retain(|option| !(option.title.is_empty() && option.value.is_empty()));
    if options.is_empty() {
        if let Some(menu) = anchored_open_menu(popup, pid) {
            for item in unsafe { copy_children(menu) } {
                options.push(PopupOption {
                    outside: true,
                    ..describe_option(item)
                });
            }
            unsafe { CFRelease(menu as _) };
            options.retain(|option| !(option.title.is_empty() && option.value.is_empty()));
        }
    }
    options
}

/// How far, in points, the middle of an open menu's chosen item may lie
/// outside its pop-up button's frame and still be over the button.
const CHOSEN_ITEM_SLACK: f64 = 4.0;

/// How many of a pop-up button's ancestors are searched for the menu it has
/// open, up to its window.
const MENU_HOLDER_DEPTH: usize = 16;

/// What an open menu's item reads, for telling whose menu it is.
struct MenuItemFacts {
    title: String,
    value: String,
    selected: Option<bool>,
    /// Whether the item carries a mark (`AXMenuItemMarkChar`): the check a
    /// pop-up button's menu puts on the option the button shows.
    marked: bool,
    /// `[x, y, width, height]` in screen points.
    frame: Option<[f64; 4]>,
}

/// The item an open menu has chosen: its one marked item, or, in a menu that
/// marks none, its one selected item. `AXSelected` follows the highlight,
/// which the pointer or the arrow keys move off the chosen option while the
/// menu stays open; the mark stays on the option the button shows.
fn chosen_item(items: &[MenuItemFacts]) -> Option<&MenuItemFacts> {
    let marked: Vec<&MenuItemFacts> = items.iter().filter(|item| item.marked).collect();
    let candidates = if marked.is_empty() {
        items
            .iter()
            .filter(|item| item.selected == Some(true))
            .collect()
    } else {
        marked
    };
    match candidates.as_slice() {
        [chosen] => Some(chosen),
        _ => None,
    }
}

/// Whether an open menu listing `items` is the menu of the pop-up button with
/// frame `popup` that shows `shown`.
///
/// AppKit lays a pop-up button's menu over the button with the chosen item
/// (the option the button shows, marked, and the one item reading selected
/// as the menu opens; see [`chosen_item`]) on top of it. So the menu is the
/// button's only when its chosen item is the option the button shows and
/// lies over the button. A menu merely lying over the button (the tall open
/// menu of a select just above it, a context menu) is not: its chosen item
/// names another value, lies elsewhere, or there is none.
fn menu_is_the_buttons(popup: [f64; 4], shown: &str, items: &[MenuItemFacts]) -> bool {
    let Some(chosen) = chosen_item(items) else {
        return false;
    };
    let Some([x, y, width, height]) = chosen.frame else {
        return false;
    };
    let [px, py, pwidth, pheight] = popup;
    let middle = y + height / 2.0;
    (already_selected(shown, &chosen.title) || already_selected(shown, &chosen.value))
        && width > 0.0
        && height > 0.0
        && middle >= py - CHOSEN_ITEM_SLACK
        && middle <= py + pheight + CHOSEN_ITEM_SLACK
        && x < px + pwidth
        && x + width > px
}

/// Where a pop-up button's menu may be open outside its own children, each
/// retained: the button's ancestors up to its window, and the application.
fn menu_holders(popup: AXUIElementRef, pid: i32) -> Vec<AXUIElementRef> {
    let mut holders = Vec::new();
    let mut current = popup;
    for _ in 0..MENU_HOLDER_DEPTH {
        let Some(parent) = (unsafe { crate::ax::bindings::copy_element_attr(current, "AXParent") })
        else {
            break;
        };
        holders.push(parent);
        current = parent;
        if unsafe { copy_string_attr(parent, "AXRole") }.as_deref() == Some("AXWindow") {
            break;
        }
    }
    let app = unsafe { crate::ax::bindings::AXUIElementCreateApplication(pid) };
    if !app.is_null() {
        holders.push(app);
    }
    holders
}

/// Every menu open outside the pop-up button's own children (see
/// [`menu_holders`]), each retained.
///
/// WebKit lists a web `<select>`'s open menu among the children of one of the
/// button's ancestors (the menu itself names no parent), not under the
/// button, and the button reports `AXExpanded` false all the while; other
/// apps hang such a menu off the application.
fn open_menus(popup: AXUIElementRef, pid: i32) -> Vec<AXUIElementRef> {
    let mut menus = Vec::new();
    for holder in menu_holders(popup, pid) {
        unsafe {
            crate::ax::bindings::AXUIElementSetMessagingTimeout(holder, POPUP_PRESS_TIMEOUT_SECONDS)
        };
        for child in unsafe { copy_children(holder) } {
            if unsafe { copy_string_attr(child, "AXRole") }.as_deref() == Some("AXMenu") {
                menus.push(child);
            } else {
                unsafe { CFRelease(child as _) };
            }
        }
        unsafe { CFRelease(holder as _) };
    }
    menus
}

fn menu_item_facts(menu: AXUIElementRef) -> Vec<MenuItemFacts> {
    unsafe { copy_children(menu) }
        .into_iter()
        .map(|item| unsafe {
            crate::ax::bindings::AXUIElementSetMessagingTimeout(item, POPUP_PRESS_TIMEOUT_SECONDS);
            let facts = MenuItemFacts {
                title: copy_string_attr(item, "AXTitle").unwrap_or_default(),
                value: copy_string_attr(item, "AXValue").unwrap_or_default(),
                selected: copy_bool_attr(item, "AXSelected"),
                marked: copy_string_attr(item, "AXMenuItemMarkChar")
                    .is_some_and(|mark| !mark.trim().is_empty()),
                frame: crate::ax::bindings::element_screen_rect(item),
            };
            CFRelease(item as _);
            facts
        })
        .collect()
}

/// The menu a pop-up button has open outside its own children (see
/// [`open_menus`]), retained: the one [`menu_is_the_buttons`] says is its.
fn anchored_open_menu(popup: AXUIElementRef, pid: i32) -> Option<AXUIElementRef> {
    let popup_frame = unsafe { crate::ax::bindings::element_screen_rect(popup) }?;
    let shown = unsafe { copy_string_attr(popup, "AXValue") }.unwrap_or_default();
    let mut found = None;
    for menu in open_menus(popup, pid) {
        if found.is_none() && menu_is_the_buttons(popup_frame, &shown, &menu_item_facts(menu)) {
            found = Some(menu);
        } else {
            unsafe { CFRelease(menu as _) };
        }
    }
    found
}

/// The entries of `now` that are not in `before`, by `same`.
fn opened_since<E: Copy>(before: &[E], now: &[E], same: impl Fn(E, E) -> bool) -> Vec<E> {
    now.iter()
        .copied()
        .filter(|menu| !before.iter().any(|earlier| same(*earlier, *menu)))
        .collect()
}

fn same_element(a: AXUIElementRef, b: AXUIElementRef) -> bool {
    unsafe {
        core_foundation::base::CFEqual(
            a as core_foundation::base::CFTypeRef,
            b as core_foundation::base::CFTypeRef,
        ) != 0
    }
}

fn release_elements(elements: &[AXUIElementRef]) {
    for element in elements {
        unsafe { CFRelease(*element as _) };
    }
}

/// Close every menu open outside the popup now that was not open in
/// `before` (from [`open_menus`] before this call opened the popup's menu):
/// one this call opened but could not tell for the popup's, which
/// [`dismiss_popup_menu`] leaves alone. `AXCancel` first, then Escape only
/// when WindowServer still shows a menu window that was not on screen in
/// `windows_before`. Returns whether the menus are seen closed.
fn close_menus_opened_since(
    popup: AXUIElementRef,
    pid: i32,
    before: &[AXUIElementRef],
    windows_before: Option<&[u32]>,
) -> bool {
    let still_open = || {
        let now = open_menus(popup, pid);
        let opened = !opened_since(before, &now, same_element).is_empty();
        release_elements(&now);
        opened
    };
    let now = open_menus(popup, pid);
    let opened = opened_since(before, &now, same_element);
    for menu in &opened {
        let _ = unsafe { perform_action(*menu, "AXCancel") };
    }
    let any_opened = !opened.is_empty();
    release_elements(&now);
    if !any_opened {
        return true;
    }
    let deadline = std::time::Instant::now() + POPUP_CLOSE_TIMEOUT;
    while still_open() {
        if std::time::Instant::now() >= deadline {
            let menu_windows =
                windows_before.and_then(|before| crate::windows::new_menu_windows(pid, before));
            return match lingering_menu(menu_windows) {
                LingeringMenu::Closed => true,
                LingeringMenu::Unknown => false,
                // The Escape goes to the app, not to the menu: only a menu
                // window really on screen makes it land on the menu rather
                // than in the app's key window.
                LingeringMenu::Open => {
                    let _ = crate::input::keyboard::press_key_no_auth(pid, "escape", &[]);
                    windows_before
                        .and_then(|before| crate::windows::wait_for_new_menus_closed(pid, before))
                        == Some(true)
                }
            };
        }
        crate::timing::sleep(POPUP_POLL_INTERVAL);
    }
    true
}

/// A menu element that outlasted `AXCancel`, as WindowServer shows it.
#[derive(Debug, PartialEq, Eq)]
enum LingeringMenu {
    /// A menu window opened since is on screen: Escape reaches the menu.
    Open,
    /// No menu window opened since is on screen: the menu closed and only its
    /// accessibility element lingers. Escape would reach the app's window.
    Closed,
    /// The window list could not be read: send nothing, say so.
    Unknown,
}

/// [`LingeringMenu`] from the count of menu windows on screen that were not
/// before the call (`None` when unknown).
fn lingering_menu(new_menu_windows: Option<usize>) -> LingeringMenu {
    match new_menu_windows {
        Some(0) => LingeringMenu::Closed,
        Some(_) => LingeringMenu::Open,
        None => LingeringMenu::Unknown,
    }
}

/// Appended to a refusal when a menu the call opened could not be seen to
/// close.
const MENU_MAY_STILL_BE_OPEN: &str = " A menu it opened may still be open.";

/// `suffix` for a message that does not end its last sentence: it ends it
/// first, and adds nothing when there is nothing to add.
fn after_sentence(suffix: &str) -> String {
    if suffix.is_empty() {
        String::new()
    } else {
        format!(".{suffix}")
    }
}

fn describe_option(element: AXUIElementRef) -> PopupOption {
    PopupOption {
        element,
        title: unsafe { copy_string_attr(element, "AXTitle") }.unwrap_or_default(),
        value: unsafe { copy_string_attr(element, "AXValue") }.unwrap_or_default(),
        outside: false,
    }
}

/// How long a pop-up button may take to show the option whose menu item was
/// pressed.
const POPUP_VALUE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1000);

/// Whether the pop-up button comes to show the option titled `title` (or
/// valued `value`) within [`POPUP_VALUE_TIMEOUT`]. A button whose value cannot
/// be read is taken at its word, as before.
fn popup_shows_option(popup: AXUIElementRef, title: &str, value: &str) -> bool {
    let deadline = std::time::Instant::now() + POPUP_VALUE_TIMEOUT;
    loop {
        let Some(shown) = (unsafe { copy_string_attr(popup, "AXValue") }) else {
            return true;
        };
        if already_selected(&shown, title) || already_selected(&shown, value) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        crate::timing::sleep(POPUP_POLL_INTERVAL);
    }
}

/// Index of the option whose title or value equals `value`, ignoring case and
/// surrounding whitespace.
fn matching_option(options: &[(String, String)], value: &str) -> Option<usize> {
    let wanted = value.trim().to_lowercase();
    options.iter().position(|(title, option_value)| {
        title.trim().to_lowercase() == wanted || option_value.trim().to_lowercase() == wanted
    })
}

fn option_pairs(options: &[PopupOption]) -> Vec<(String, String)> {
    options
        .iter()
        .map(|option| (option.title.clone(), option.value.clone()))
        .collect()
}

/// Whether a popup whose value reads `current` already shows `value`, by the
/// same rule an option is matched with.
fn already_selected(current: &str, value: &str) -> bool {
    !value.trim().is_empty()
        && matching_option(&[(current.to_owned(), String::new())], value).is_some()
}

fn describe_available(options: &[PopupOption]) -> String {
    options
        .iter()
        .map(|option| {
            let label = if option.title.is_empty() {
                &option.value
            } else {
                &option.title
            };
            format!("\"{label}\"")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether the popup's menu is open right now.
///
/// A popup that reports `AXExpanded` says so itself. A Chromium `<select>`
/// does, and has to be asked: once its menu has been opened, it keeps
/// listing the items under an `AXMenu` after the menu closes. A WebKit
/// `<select>` reports false even while its menu, hung elsewhere, is open, so
/// a popup reading false is open when such a menu lies over it. Otherwise an
/// `AXMenu` child that already lists items is an open menu: a closed AppKit
/// popup has an empty `AXMenu` (or none).
fn popup_menu_is_open(popup: AXUIElementRef, pid: i32) -> bool {
    match unsafe { copy_bool_attr(popup, "AXExpanded") } {
        Some(true) => return true,
        Some(false) => return has_anchored_open_menu(popup, pid),
        None => {}
    }
    let mut open = false;
    for child in unsafe { copy_children(popup) } {
        if unsafe { copy_string_attr(child, "AXRole") }.as_deref() == Some("AXMenu") {
            let items = unsafe { copy_children(child) };
            open |= !items.is_empty();
            for item in items {
                unsafe { CFRelease(item as _) };
            }
        }
        unsafe { CFRelease(child as _) };
    }
    open || has_anchored_open_menu(popup, pid)
}

fn has_anchored_open_menu(popup: AXUIElementRef, pid: i32) -> bool {
    anchored_open_menu(popup, pid)
        .map(|menu| unsafe { CFRelease(menu as _) })
        .is_some()
}

/// Send `AXCancel` to the popup's menu, under it or open over it: closes an
/// open AppKit or WebKit menu, and does nothing to one that is closed.
fn cancel_popup_menu(popup: AXUIElementRef, pid: i32) {
    for child in unsafe { copy_children(popup) } {
        let role = unsafe { copy_string_attr(child, "AXRole") }.unwrap_or_default();
        if role == "AXMenu" {
            let _ = unsafe { perform_action(child, "AXCancel") };
        }
        unsafe { CFRelease(child as _) };
    }
    if let Some(menu) = anchored_open_menu(popup, pid) {
        let _ = unsafe { perform_action(menu, "AXCancel") };
        unsafe { CFRelease(menu as _) };
    }
}

/// Close a menu this call opened, without choosing anything. `AXCancel` is
/// enough for AppKit; Chromium's menu ignores it, so it gets Escape sent to
/// the app (the open menu is what receives it). A popup that reports
/// `AXExpanded` is a Chromium `<select>`: it gets Escape at once when it
/// reads expanded, instead of after waiting out `AXCancel`, and nothing when
/// it reads closed with no menu open over it (a WebKit `<select>` reads
/// closed with its menu open). Any other popup gets `AXCancel` (harmless when
/// closed) and falls back to Escape when its menu is still open after that.
fn dismiss_popup_menu(popup: AXUIElementRef, pid: i32) {
    match unsafe { copy_bool_attr(popup, "AXExpanded") } {
        Some(false) if !has_anchored_open_menu(popup, pid) => return,
        Some(true) => {}
        _ => {
            cancel_popup_menu(popup, pid);
            if popup_menu_closes(popup, pid) {
                return;
            }
        }
    }
    let _ = crate::input::keyboard::press_key_no_auth(pid, "escape", &[]);
    popup_menu_closes(popup, pid);
}

/// Poll until the popup's menu reads closed, for at most
/// `POPUP_CLOSE_TIMEOUT`. Returns whether it closed.
fn popup_menu_closes(popup: AXUIElementRef, pid: i32) -> bool {
    let deadline = std::time::Instant::now() + POPUP_CLOSE_TIMEOUT;
    loop {
        if !popup_menu_is_open(popup, pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        crate::timing::sleep(POPUP_POLL_INTERVAL);
    }
}

/// Whether a popup belongs to a Chromium renderer (Chrome-family browsers and
/// Electron apps), whose `<select>` menu is a native popup.
fn is_chromium_popup_owner(pid: i32) -> bool {
    let bundle_id = crate::apps::bundle_id_for_pid(pid).unwrap_or_default();
    super::type_text::is_chromium_identity(&bundle_id)
        || crate::browser::electron_js::ElectronJs::is_electron(pid)
}

/// How long after an option was pressed a Chromium `<select>` may take to
/// open its menu again.
const MENU_REOPEN_WINDOW: std::time::Duration = std::time::Duration::from_millis(400);

/// Whether the popup's menu is open after one of its options was pressed.
/// A Chromium `<select>` closes its menu on the choice and opens it again a
/// moment later, so its popup is watched for a short while; any other
/// popup's menu closes on the press, and is read once.
fn menu_left_open(popup: AXUIElementRef, pid: i32) -> bool {
    if !is_chromium_popup_owner(pid) {
        return popup_menu_is_open(popup, pid);
    }
    let deadline = std::time::Instant::now() + MENU_REOPEN_WINDOW;
    loop {
        if popup_menu_is_open(popup, pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        crate::timing::sleep(POPUP_POLL_INTERVAL);
    }
}

/// The pop-up button `element` is an option of, retained: an `AXMenuItem`
/// that is the button's own child (a closed Chromium `<select>` lists the
/// option it shows so) or an item of the `AXMenu` under it (its open menu).
pub(super) fn popup_of_option(element: AXUIElementRef) -> Option<AXUIElementRef> {
    if unsafe { copy_string_attr(element, "AXRole") }.as_deref() != Some("AXMenuItem") {
        return None;
    }
    let mut current = unsafe { crate::ax::bindings::copy_element_attr(element, "AXParent") }?;
    for _ in 0..2 {
        match unsafe { copy_string_attr(current, "AXRole") }.as_deref() {
            Some("AXPopUpButton") => return Some(current),
            Some("AXMenu") => {
                let parent = unsafe { crate::ax::bindings::copy_element_attr(current, "AXParent") };
                unsafe { CFRelease(current as _) };
                current = parent?;
            }
            _ => break,
        }
    }
    unsafe { CFRelease(current as _) };
    None
}

/// How a choice through an option names its pop-up button: by its title, or
/// by its accessibility description when it has no title (an AppKit pop-up
/// labelled for accessibility), or by role alone.
fn popup_option_subject(title: &str, description: Option<&str>, item_index: usize) -> String {
    let name = Some(title.trim())
        .filter(|name| !name.is_empty())
        .or_else(|| description.map(str::trim).filter(|name| !name.is_empty()));
    match name {
        Some(name) => format!("the AXPopUpButton \"{name}\" of menu item [{item_index}]"),
        None => format!("the AXPopUpButton of menu item [{item_index}]"),
    }
}

/// What a press on an option of a pop-up button does: it chooses that option
/// on the button, as `set_value` with the option's text does. `None` when
/// `item` is no pop-up button's option, or has no text to choose it by.
///
/// Pressing the item itself is not safe for a Chromium `<select>`: the press
/// both chooses the option and toggles the menu, so an item of its open menu
/// leaves the menu open again, and the one item a closed `<select>` lists
/// (the option it shows) opens the menu, raising the browser window, and can
/// take the browser down.
pub(super) fn choose_popup_option_item(
    item: AXUIElementRef,
    item_index: usize,
    pid: i32,
    window_id: u32,
) -> Option<ToolResult> {
    let title = unsafe { copy_string_attr(item, "AXTitle") }.unwrap_or_default();
    let wanted = if title.trim().is_empty() {
        unsafe { copy_string_attr(item, "AXValue") }.unwrap_or_default()
    } else {
        title
    };
    if wanted.trim().is_empty() {
        return None;
    }
    let popup = popup_of_option(item)?;
    let popup_title = unsafe { copy_string_attr(popup, "AXTitle") }.unwrap_or_default();
    let subject = popup_option_subject(
        &popup_title,
        unsafe { copy_string_attr(popup, "AXDescription") }.as_deref(),
        item_index,
    );
    let chosen = select_popup_option(
        popup,
        item_index,
        pid,
        window_id,
        &wanted,
        &popup_title,
        &subject,
    );
    let shown = unsafe { copy_string_attr(popup, "AXValue") };
    unsafe { CFRelease(popup as _) };
    Some(match chosen {
        Ok(detail) => {
            let confirmed = shown
                .as_deref()
                .is_some_and(|s| already_selected(s, &wanted));
            let mut structured = serde_json::json!({
                "path": "ax",
                "verified": confirmed,
                "effect": if confirmed { "confirmed" } else { "unverifiable" },
            });
            // The button read back showing the option is the proof.
            if confirmed {
                structured["evidence"] = serde_json::json!([{ "kind": "accessibility_readback" }]);
            }
            ToolResult::text(detail).with_structured(structured)
        }
        Err(error) => ToolResult::error(format!("click: {error}")),
    })
}

/// Whether pressing `element` would open a Chromium or Electron `<select>`
/// menu: an `AXPopUpButton` inside web content of a Chromium renderer. The
/// browser's own toolbar popups have no web-area ancestor and do not match.
pub(super) fn is_chromium_web_select(pid: i32, window_id: u32, element: AXUIElementRef) -> bool {
    unsafe { copy_string_attr(element, "AXRole") }.as_deref() == Some("AXPopUpButton")
        && is_chromium_popup_owner(pid)
        && lists_its_options(element)
        && super::type_text::target_in_web_area(
            pid,
            Some((element as usize, None)),
            Some(window_id),
        )
}

/// Whether `element` is web content of a Chromium renderer, where a
/// `<select>` may be.
pub(super) fn is_chromium_web_content(pid: i32, window_id: u32, element: AXUIElementRef) -> bool {
    is_chromium_popup_owner(pid)
        && super::type_text::target_in_web_area(
            pid,
            Some((element as usize, None)),
            Some(window_id),
        )
}

/// Whether a web pop-up button lists its options as accessibility children,
/// as a native `<select>` does (the option it shows while closed, its menu
/// while open). Chromium gives an ARIA menu button (`aria-haspopup`) the
/// same role and pop-up attributes, but no such children: its menu is drawn
/// in the page, so pressing it opens nothing that could raise the window.
fn lists_its_options(element: AXUIElementRef) -> bool {
    let children = unsafe { crate::ax::bindings::copy_children(element) };
    let roles: Vec<Option<String>> = children
        .iter()
        .map(|child| unsafe { copy_string_attr(*child, "AXRole") })
        .collect();
    for child in children {
        unsafe { CFRelease(child as _) };
    }
    roles_list_options(&roles)
}

fn roles_list_options(child_roles: &[Option<String>]) -> bool {
    child_roles
        .iter()
        .any(|role| matches!(role.as_deref(), Some("AXMenuItem" | "AXMenu")))
}

/// Whether `window_id` is already the front window: its app is the active
/// one and the window is that app's topmost on-screen window. Opening a
/// `<select>`'s menu there brings nothing forward, so it is not refused.
pub(super) fn select_window_in_front(window_id: u32) -> bool {
    crate::cursor::overlay::target_is_frontmost_visible_window(
        u64::from(window_id),
        crate::apps::frontmost_pid(),
        &crate::windows::visible_windows(),
    )
}

/// Whether a background press that would open a web `<select>`'s menu is
/// refused: it is, unless the select's window is already the front window,
/// which the menu cannot raise.
/// `window_in_front` is read only for a web select.
pub(super) fn select_menu_open_refused(
    web_select: bool,
    window_in_front: impl FnOnce() -> bool,
) -> bool {
    web_select && !window_in_front()
}

/// Whether a press is one that chooses the option it lands on, when it lands
/// on an option of a pop-up button (see `choose_popup_option_item`): a
/// single plain left press. A show-menu or a right or double press is not.
pub(super) fn press_chooses_option(action: &str, button: &str, count: usize) -> bool {
    action == "press" && button == "left" && count == 1
}

/// Refusal for a background press on an option of a pop-up button that it
/// could not choose by name (it has no title or value). Pressing the item
/// itself is not safe (see `choose_popup_option_item`), so nothing is sent.
pub(super) fn unnamed_option_press_refusal(
    pid: i32,
    window_id: u32,
) -> cua_driver_core::protocol::ToolResult {
    cua_driver_core::protocol::ToolResult::error(
        "Not pressed: this is an option of a pop-up button with no text to choose it by, and \
         pressing it in the background can open the menu and bring its window forward, so \
         nothing was sent. Choose an option with set_value on the pop-up button and the \
         option's text.",
    )
    .with_structured(serde_json::json!({
        "code": "popup_option_without_text",
        "effect": "refused",
        "pid": pid,
        "window_id": window_id,
        "escalation": {
            "recommended": "set_value",
            "reason": "an option with no text cannot be chosen by name, and pressing it can open the menu",
        },
    }))
}

/// Refusal for a background press that would open a Chromium `<select>` menu
/// (CUA-1795). Opening it orders the browser window above the user's window
/// for at least a frame, which undoing afterwards cannot hide; `set_value`
/// selects through the page's type-ahead and never opens the menu.
pub(super) fn chromium_select_open_refusal(
    pid: i32,
    window_id: u32,
    element_index: Option<usize>,
    element: AXUIElementRef,
) -> cua_driver_core::protocol::ToolResult {
    let title = unsafe { copy_string_attr(element, "AXTitle") }.unwrap_or_default();
    let current = unsafe { copy_string_attr(element, "AXValue") }.unwrap_or_default();
    let target = match element_index {
        Some(index) => format!("[{index}] AXPopUpButton \"{title}\""),
        None => format!("the AXPopUpButton \"{title}\" at that point"),
    };
    // At a point of a window behind another one, the element is read from
    // the window's tree, which has no drawing order: something the page draws
    // over the dropdown is not seen there.
    let over_it = if element_index.is_none() {
        " If the click was meant for something drawn over the dropdown, click \
         that element by its element_token instead."
    } else {
        ""
    };
    cua_driver_core::protocol::ToolResult::error(format!(
        "Not opened: {target} is a web dropdown (<select>). In the background, opening its \
         menu brings the browser window above the user's window, so nothing was sent. Its \
         current value is \"{current}\". Choose an option in one call with \
         set_value(element_token, \"<option text>\"): it types the option's text into the \
         closed control and the menu never opens. Open the menu with \
         delivery_mode:\"foreground\" only if the user agreed to the browser coming \
         forward.{over_it}"
    ))
    .with_structured(serde_json::json!({
        "code": "select_menu_would_raise_window",
        "effect": "refused",
        "pid": pid,
        "window_id": window_id,
        "current_value": current,
        "escalation": {
            "recommended": "set_value",
            "reason": "a background <select> is chosen with set_value; opening its menu would raise the browser window",
        },
    }))
}

/// Refusal for a background pixel click into a browser page of a window
/// behind another window of the app, where what is under the point could
/// not be read: it may be a `<select>`, whose menu would raise the window.
pub(super) fn chromium_point_unverified_refusal(
    pid: i32,
    window_id: u32,
) -> cua_driver_core::protocol::ToolResult {
    cua_driver_core::protocol::ToolResult::error(
        "Not clicked: that point is in a web page of a window behind another window of the \
         browser, and the element under it could not be read, so nothing was sent. It may \
         be a web dropdown (<select>), whose menu would bring the browser window above the \
         user's window. Click the element by its element_token instead, or use \
         delivery_mode:\"foreground\" only if the user agreed to the browser coming forward."
            .to_string(),
    )
    .with_structured(serde_json::json!({
        "code": "point_unverified_in_covered_page",
        "effect": "refused",
        "pid": pid,
        "window_id": window_id,
        "escalation": {
            "recommended": "element_token",
            "reason": "the element under a point of a covered browser window could not be read",
        },
    }))
}

/// How long the page may take to apply a type-ahead selection.
const TYPEAHEAD_SETTLE: std::time::Duration = std::time::Duration::from_millis(800);

/// Select a background Chromium `<select>` without opening its menu.
///
/// Chromium shows a `<select>` menu as a native popup. Opening it orders the
/// whole browser window above the user's window, and the window stays there
/// after the menu closes; re-activating the user's app does not reorder it
/// (Bench v2: WF-02 to WF-08, IR-05, IR-06, MA-02, CDB-G04). A focused closed
/// `<select>` takes the page's own type-ahead instead: typing an option's
/// label selects it and fires `input` and `change`, and the menu never opens.
///
/// Returns `None` when this route does not apply or did not land on `value`;
/// the caller then falls back to opening the menu.
///
/// This holds while the browser is the front app too, with the popup in one
/// of its other windows: keys reach the popup's window through the same
/// in-app key scope, while opening the menu would order that window above
/// the one the user is looking at and leave the menu open after the choice.
fn select_chromium_popup_by_typeahead(
    popup: AXUIElementRef,
    pid: i32,
    window_id: u32,
    value: &str,
    subject: &str,
) -> Option<String> {
    let wanted = value.trim();
    if wanted.is_empty() || popup_menu_is_open(popup, pid) || !is_chromium_popup_owner(pid) {
        return None;
    }
    let selected = || unsafe { copy_string_attr(popup, "AXValue") }.unwrap_or_default();
    let matches = |current: &str| current.trim().to_lowercase() == wanted.to_lowercase();
    // Focus moves inside the page only: no activation, no window order change.
    unsafe { crate::ax::bindings::set_bool_attr_true(popup, "AXFocused") };
    crate::timing::sleep(POPUP_POLL_INTERVAL);
    if unsafe { copy_bool_attr(popup, "AXFocused") } != Some(true) {
        return None;
    }
    // Keys go to the window's focused element, so the window must be the
    // app's key window (in-app records only; the app is not activated).
    let _scope = super::key_scope(pid, Some(window_id)).ok()?;
    crate::input::keyboard::type_text(pid, wanted).ok()?;
    let deadline = std::time::Instant::now() + TYPEAHEAD_SETTLE;
    loop {
        let current = selected();
        if matches(&current) {
            return Some(format!(
                "✅ Selected '{current}' in {subject} by typing its label into the focused \
                 control (the menu was not opened, so the window order did not change)."
            ));
        }
        if std::time::Instant::now() >= deadline {
            tracing::debug!(
                pid,
                wanted,
                current,
                "type-ahead did not select the option; opening the menu"
            );
            return None;
        }
        crate::timing::sleep(POPUP_POLL_INTERVAL);
    }
}

fn select_popup_option(
    element: AXUIElementRef,
    element_index: usize,
    pid: i32,
    window_id: u32,
    value: &str,
    element_title: &str,
    subject: &str,
) -> anyhow::Result<String> {
    // Pressing the item of the option a Chromium <select> already shows
    // empties it, even in its open menu, so a value it already shows is left
    // as it is, on every route. A menu an earlier click left open is closed
    // without choosing anything.
    let current = unsafe { copy_string_attr(element, "AXValue") }.unwrap_or_default();
    if already_selected(&current, value) {
        if popup_menu_is_open(element, pid) {
            dismiss_popup_menu(element, pid);
        }
        return Ok(format!(
            "✅ '{}' is already selected in {subject}; nothing was changed.",
            current.trim()
        ));
    }
    if let Some(detail) =
        select_chromium_popup_by_typeahead(element, pid, window_id, value, subject)
    {
        return Ok(detail);
    }
    let mut options = popup_options(element, pid);
    let mut opened_menu = false;
    let mut press_thread = None;
    // The menus open outside the popup before this call opened its menu, so
    // that a refusal can close the one it opened even when it cannot tell it
    // for the popup's.
    let mut menus_before: Option<Vec<AXUIElementRef>> = None;
    // The app's menu windows on screen then, as WindowServer lists them.
    let mut menu_windows_before: Option<Vec<u32>> = None;
    // Closes what this call opened; the suffix for its refusal says when a
    // menu could not be seen to close.
    let close_opened = |menus_before: &Option<Vec<AXUIElementRef>>,
                        menu_windows_before: &Option<Vec<u32>>|
     -> &'static str {
        dismiss_popup_menu(element, pid);
        match menus_before {
            Some(before)
                if !close_menus_opened_since(
                    element,
                    pid,
                    before,
                    menu_windows_before.as_deref(),
                ) =>
            {
                MENU_MAY_STILL_BE_OPEN
            }
            _ => "",
        }
    };

    if matching_option(&option_pairs(&options), value).is_none() {
        // Safari/WebKit: no AX children while the popup is closed. Set the
        // <select> through the DOM instead of opening a menu.
        if options.is_empty() {
            let app_name = crate::apps::get_app_name_for_pid(pid).unwrap_or_default();
            if app_name == "Safari" {
                return set_select_via_js(element_index, element_title, value);
            }
        }
        // AppKit NSPopUpButton and Chromium <select> publish their items only
        // while the menu is open (a closed Chromium popup lists just the
        // selected one). Open it, wait for the full list, press the match,
        // and close the menu again whatever happens. The menu's tracking
        // steals key focus; in the background the key-focus guard armed by
        // the caller hands it straight back to the user's front window.
        //
        // The AXPress returns only once the app's menu tracking lets it (or
        // the messaging timeout fires), so run it on its own thread and read
        // the items as soon as they appear: the menu, and with it the key
        // focus it holds, stays open for the shortest time.
        let already_open = popup_menu_is_open(element, pid);
        let closed_titles = if already_open {
            Vec::new()
        } else {
            option_pairs(&options)
        };
        release_options(&options);
        opened_menu = true;
        // A menu left open by an earlier click is already showing its items;
        // pressing again would close it.
        if !already_open {
            menus_before = Some(open_menus(element, pid));
            menu_windows_before = crate::windows::menu_window_ids(pid);
            let popup_address = element as usize;
            press_thread = Some(std::thread::spawn(move || unsafe {
                let popup = popup_address as AXUIElementRef;
                crate::ax::bindings::AXUIElementSetMessagingTimeout(
                    popup,
                    POPUP_PRESS_TIMEOUT_SECONDS,
                );
                let _ = perform_action(popup, "AXPress");
                crate::ax::bindings::AXUIElementSetMessagingTimeout(popup, 0.0);
            }));
        }
        let deadline = std::time::Instant::now() + POPUP_OPEN_TIMEOUT;
        let mut last_seen: Vec<(String, String)> = Vec::new();
        let mut stable_polls = 0;
        loop {
            options = popup_options(element, pid);
            let seen = option_pairs(&options);
            if matching_option(&seen, value).is_some() {
                break;
            }
            // The menu is open once the list differs from the closed one; it
            // is complete once the list stops changing.
            if !seen.is_empty() && seen != closed_titles {
                stable_polls = if seen == last_seen {
                    stable_polls + 1
                } else {
                    0
                };
                if stable_polls >= POPUP_STABLE_POLLS {
                    break;
                }
            }
            last_seen = seen;
            if std::time::Instant::now() >= deadline {
                break;
            }
            release_options(&options);
            crate::timing::sleep(POPUP_POLL_INTERVAL);
        }
        if options.is_empty() {
            let still_open = close_opened(&menus_before, &menu_windows_before);
            if let Some(press) = press_thread.take() {
                let _ = press.join();
            }
            if let Some(before) = menus_before.take() {
                release_elements(&before);
            }
            anyhow::bail!(
                "{subject} exposed no options even after its menu was opened, so nothing was \
                 selected. Click the popup, then choose the option with press_key (down, \
                 return) or a pixel click on the item.{still_open}"
            )
        }
    }

    let result = match matching_option(&option_pairs(&options), value) {
        Some(i) => {
            let option = &options[i];
            let err = unsafe { perform_action(option.element, "AXPress") };
            let label = if option.title.is_empty() {
                &option.value
            } else {
                &option.title
            };
            // An item of a menu found outside the button is checked on the
            // button afterwards: it must now show that option.
            let took =
                || !option.outside || popup_shows_option(element, &option.title, &option.value);
            if err == kAXErrorSuccess && !took() {
                let still_open = if opened_menu {
                    close_opened(&menus_before, &menu_windows_before)
                } else {
                    ""
                };
                let shown = unsafe { copy_string_attr(element, "AXValue") }.unwrap_or_default();
                Err(anyhow::anyhow!(
                    "{subject} shows '{}' after its '{label}' menu item was pressed, so the \
                     selection did not take. Read the window again before retrying.{still_open}",
                    shown.trim()
                ))
            } else if err == kAXErrorSuccess {
                // Whatever the toolkit, no menu is left open: a Chromium
                // <select> takes the press as its choice and then opens its
                // menu again (pressing an option toggles the menu).
                let left_open = menu_left_open(element, pid);
                let still_open = if left_open {
                    close_opened(&menus_before, &menu_windows_before)
                } else {
                    ""
                };
                Ok(format!(
                    "✅ Selected '{label}' in {subject} via AX menu item AXPress{}.{still_open}",
                    match (opened_menu, still_open.is_empty()) {
                        (true, true) => {
                            " (the popup's menu was opened for the selection and closed again)"
                        }
                        (false, true) if left_open => " (its menu was closed again)",
                        _ => "",
                    }
                ))
            } else {
                let still_open = if opened_menu {
                    close_opened(&menus_before, &menu_windows_before)
                } else {
                    ""
                };
                Err(anyhow::anyhow!(
                    "AXPress on menu item failed with error {err}{}",
                    after_sentence(still_open)
                ))
            }
        }
        None => {
            let still_open = if opened_menu {
                close_opened(&menus_before, &menu_windows_before)
            } else {
                ""
            };
            Err(anyhow::anyhow!(
                "No option matching '{value}' in {subject}. Available: [{}]{}",
                describe_available(&options),
                after_sentence(still_open)
            ))
        }
    };
    // The opening AXPress returns once the menu is closed or its timeout
    // fires; wait for it so no AX call outlives this tool call.
    if let Some(press) = press_thread {
        let _ = press.join();
    }
    if let Some(before) = menus_before {
        release_elements(&before);
    }
    release_options(&options);
    result
}

#[cfg(test)]
mod popup_option_tests {
    use super::{
        already_selected, lingering_menu, matching_option, menu_is_the_buttons, opened_since,
        LingeringMenu, MenuItemFacts,
    };

    /// A menu element that outlasts `AXCancel` gets an Escape only while a
    /// menu window opened since is really on screen; otherwise the Escape
    /// would land in the app's key window.
    #[test]
    fn escape_goes_only_to_a_menu_window_on_screen() {
        assert_eq!(lingering_menu(Some(1)), LingeringMenu::Open);
        assert_eq!(lingering_menu(Some(0)), LingeringMenu::Closed);
        assert_eq!(lingering_menu(None), LingeringMenu::Unknown);
    }

    fn pairs(titles: &[&str]) -> Vec<(String, String)> {
        titles
            .iter()
            .map(|title| ((*title).to_owned(), String::new()))
            .collect()
    }

    #[test]
    fn matches_title_ignoring_case_and_whitespace() {
        let options = pairs(&["Open", "Duplicate", "Closed"]);
        assert_eq!(matching_option(&options, "duplicate"), Some(1));
        assert_eq!(matching_option(&options, "  Closed "), Some(2));
        assert_eq!(matching_option(&options, "Pending"), None);
    }

    #[test]
    fn matches_value_when_title_differs() {
        let options = vec![("Duplicate of".to_owned(), "dup".to_owned())];
        assert_eq!(matching_option(&options, "DUP"), Some(0));
    }

    #[test]
    fn a_popup_already_showing_the_value_is_left_alone() {
        assert!(already_selected("Business", "business"));
        assert!(already_selected(" Team ", "Team"));
        assert!(!already_selected("Team", "Business"));
        assert!(!already_selected("", "Business"));
        assert!(!already_selected("", " "));
    }

    fn months(selected: usize, top: f64) -> Vec<MenuItemFacts> {
        ["January", "February", "March", "April", "May", "June"]
            .iter()
            .enumerate()
            .map(|(index, title)| MenuItemFacts {
                title: (*title).to_owned(),
                value: String::new(),
                selected: Some(index == selected),
                marked: false,
                frame: Some([-447.0, top + 22.0 * index as f64, 86.0, 22.0]),
            })
            .collect()
    }

    /// Two stacked WebKit selects with the same options, as read with the
    /// first one's menu open: the menu (January chosen) lies over both.
    const FROM: [f64; 4] = [-432.0, 1125.0, 80.0, 20.0];
    const TO: [f64; 4] = [-432.0, 1162.0, 80.0, 20.0];

    #[test]
    fn an_open_menu_is_the_buttons_whose_option_it_lays_over_it() {
        assert!(menu_is_the_buttons(FROM, "January", &months(0, 1122.0)));
        // Opened near the top of a display, laid over it all the same.
        assert!(menu_is_the_buttons(
            [-432.0, -300.0, 80.0, 20.0],
            "March",
            &months(2, -346.0)
        ));
    }

    #[test]
    fn another_selects_open_menu_over_the_button_is_not_its_menu() {
        let from_menu = months(0, 1122.0);
        // The neighbour shows another month, or the same one.
        assert!(!menu_is_the_buttons(TO, "February", &from_menu));
        assert!(!menu_is_the_buttons(TO, "January", &from_menu));
        // Even the item lying right over the neighbour, naming its value.
        assert!(!menu_is_the_buttons(TO, "March", &from_menu));
        // A menu with no selected item (a context menu) is no button's.
        let mut context = months(0, 1122.0);
        context[0].selected = Some(false);
        assert!(!menu_is_the_buttons(FROM, "January", &context));
        // Nor is one whose selected item is not what the button shows.
        assert!(!menu_is_the_buttons(FROM, "February", &from_menu));
    }

    /// The first select's menu with January marked, as it opened, and the
    /// highlight (`AXSelected`) since moved down onto March, which lies over
    /// the second select.
    fn from_menu_highlighting_march() -> Vec<MenuItemFacts> {
        let mut menu = months(2, 1122.0);
        menu[0].marked = true;
        menu
    }

    #[test]
    fn a_moved_highlight_does_not_hand_the_menu_to_another_select() {
        let menu = from_menu_highlighting_march();
        // Without the mark, the highlight alone would make it the second
        // select's menu: March is selected, shown there, and over it.
        let unmarked: Vec<MenuItemFacts> = months(2, 1122.0);
        assert!(menu_is_the_buttons(TO, "March", &unmarked));
        // The marked option decides: it is the first select's menu still.
        assert!(!menu_is_the_buttons(TO, "March", &menu));
        assert!(menu_is_the_buttons(FROM, "January", &menu));
    }

    #[test]
    fn a_menu_marking_several_items_is_no_buttons() {
        let mut menu = months(0, 1122.0);
        menu[0].marked = true;
        menu[3].marked = true;
        assert!(!menu_is_the_buttons(FROM, "January", &menu));
    }

    #[test]
    fn menus_opened_since_are_the_new_ones() {
        assert_eq!(
            opened_since(&[1, 2], &[2, 3, 1, 4], |a, b| a == b),
            vec![3, 4]
        );
        assert!(opened_since(&[1, 2], &[2, 1], |a, b| a == b).is_empty());
        assert_eq!(opened_since(&[], &[5], |a: i32, b| a == b), vec![5]);
    }
}

// ── Safari JavaScript fallback ───────────────────────────────────────────────

/// Set an HTML `<select>` value in Safari via `osascript do JavaScript`.
/// Searches all `<select>` elements for an `<option>` whose text or value matches
/// `value` (case-insensitive), then sets it and dispatches a `change` event.
fn set_select_via_js(
    element_index: usize,
    element_title: &str,
    value: &str,
) -> anyhow::Result<String> {
    crate::apple_events::ensure_permitted("com.apple.Safari", "Safari")
        .map_err(|r| anyhow::anyhow!("{}: {}", r.code, r.reason))?;
    // Percent-encode the lowercased value using only unreserved URL characters
    // as the allowed set, matching the Swift reference's percent-encoding approach.
    // This makes the string safe to embed in both a JS single-quoted string
    // (via decodeURIComponent) and an AppleScript double-quoted string.
    let v_low = value.to_lowercase();
    let v_encoded = percent_encode_unreserved(&v_low);

    // JavaScript that matches the Swift reference verbatim.
    let js = format!(
        "(function(){{\
         var v=decodeURIComponent('{v_encoded}');\
         var ss=document.querySelectorAll('select'),opts=[];\
         for(var i=0;i<ss.length;i++){{\
         for(var j=0;j<ss[i].options.length;j++){{\
         var t=ss[i].options[j].text.toLowerCase(),\
         u=ss[i].options[j].value.toLowerCase();\
         opts.push(t+'|'+u);\
         if(t===v||u===v){{\
         ss[i].value=ss[i].options[j].value;\
         ss[i].dispatchEvent(new Event('change',{{bubbles:true}}));\
         return 'SET:'+ss[i].value;}}}}\
         }}return 'NOTFOUND:'+opts.join(',');\
         }})()"
    );

    let apple_script =
        format!("tell application \"Safari\" to do JavaScript \"{js}\" in front document");

    // Spawn osascript with a 10-second deadline. A stuck Safari permission
    // prompt or unresponsive renderer can cause wait() to block indefinitely,
    // which would stall the MCP tool handler permanently.
    let mut child = std::process::Command::new("osascript")
        .arg("-e")
        .arg(&apple_script)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("osascript launch failed: {e}"))?;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    anyhow::bail!("osascript timed out after 10 seconds");
                }
                crate::timing::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => anyhow::bail!("osascript wait error: {e}"),
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| anyhow::anyhow!("osascript output error: {e}"))?;

    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();

    if let Some(dom_val) = raw.strip_prefix("SET:") {
        Ok(format!(
            "✅ Set select [{element_index}] '{element_title}' to '{value}' via \
             Safari JavaScript (DOM value: \"{dom_val}\")."
        ))
    } else if let Some(available) = raw.strip_prefix("NOTFOUND:") {
        anyhow::bail!(
            "No <option> matching '{value}' found in any <select>. \
             Available (text|value): {available}"
        )
    } else if raw.is_empty() && !out.status.success() {
        let err_text = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("osascript failed: {}", err_text.trim())
    } else {
        anyhow::bail!(
            "JavaScript returned unexpected output: {}",
            &raw[..raw.len().min(200)]
        )
    }
}

// ── Percent-encoding helper ──────────────────────────────────────────────────

/// Percent-encode a string, leaving only unreserved URL characters (`-._~` +
/// alphanumerics) unencoded.  Matches the Swift reference's approach.
fn percent_encode_unreserved(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_' || b == b'~' {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(hex_digit(b >> 4));
            out.push(hex_digit(b & 0xF));
        }
    }
    out
}

fn hex_digit(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        10..=15 => (b'A' + n - 10) as char,
        _ => '0',
    }
}

#[cfg(test)]
mod tests {
    use super::{
        apply_surface_trust, apply_verification_label, calc_cell_record, classify_write,
        confirms_combo_box, file_name_needs_rename, is_file_name_cell, is_get_info_name_field,
        left_empty, moved, not_a_finite_number, not_applied_result, outside_range,
        popup_option_subject, press_chooses_option, refusal_result, roles_list_options,
        select_menu_open_refused, takes_text, unnamed_option_press_refusal, write_not_applied,
        FieldSettle, Refusal, SetValueOutcome, FIELD_QUIET, GET_INFO_RENAME_ROUTE,
        LIST_RENAME_ROUTE,
    };
    use std::time::Duration;

    #[test]
    fn a_select_whose_window_is_already_in_front_opens_its_menu() {
        // Nothing to raise: the press goes through.
        assert!(!select_menu_open_refused(true, || true));
        // Behind the person's window, it is refused before anything is sent.
        assert!(select_menu_open_refused(true, || false));
        // Anything but a web select is not refused, and the window list is
        // not read for it.
        assert!(!select_menu_open_refused(false, || {
            panic!("the window list is read only for a web select")
        }));
    }

    #[test]
    fn a_plain_press_on_an_option_chooses_it() {
        assert!(press_chooses_option("press", "left", 1));
        // A show-menu (a right press maps to one), a double press or another
        // button presses the item as before.
        assert!(!press_chooses_option("show_menu", "left", 1));
        assert!(!press_chooses_option("press", "right", 1));
        assert!(!press_chooses_option("press", "left", 2));
    }

    #[test]
    fn an_option_with_no_text_is_refused_not_pressed() {
        let refusal = unnamed_option_press_refusal(7, 9);
        assert_eq!(refusal.is_error, Some(true));
        let structured = refusal.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "popup_option_without_text");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["escalation"]["recommended"], "set_value");
    }

    #[test]
    fn only_a_pop_up_that_lists_its_options_is_a_native_select() {
        let roles = |names: &[&str]| -> Vec<Option<String>> {
            names.iter().map(|name| Some((*name).to_owned())).collect()
        };
        // A closed <select> lists the option it shows; an open one, its menu.
        assert!(roles_list_options(&roles(&["AXMenuItem"])));
        assert!(roles_list_options(&roles(&["AXMenu"])));
        // An ARIA menu button (its menu drawn in the page) lists none.
        assert!(!roles_list_options(&roles(&[])));
        assert!(!roles_list_options(&roles(&["AXStaticText", "AXImage"])));
        assert!(!roles_list_options(&[None]));
    }

    #[test]
    fn a_number_that_is_not_finite_is_no_reading() {
        for value in ["NaN", "nan", " inf", "-inf", "infinity"] {
            assert!(not_a_finite_number(value), "{value}");
        }
        for value in ["0", "0.5", "100", "-3", "", "50 %", "Off"] {
            assert!(!not_a_finite_number(value), "{value}");
        }
    }

    #[test]
    fn a_number_control_left_empty_by_a_value_refused_it() {
        // Chrome's number field (AXIncrementor) empties on text it cannot read.
        assert!(left_empty("AXIncrementor", "abc", Some("")));
        assert!(left_empty("AXSlider", "12", Some(" ")));
        // Clearing it on purpose, a value it shows, or a value it hides.
        assert!(!left_empty("AXIncrementor", "", Some("")));
        assert!(!left_empty("AXIncrementor", "42", Some("42")));
        assert!(!left_empty("AXIncrementor", "42", None));
        // A text field may read empty whatever it was given.
        assert!(!left_empty("AXTextField", "abc", Some("")));
    }

    #[test]
    fn a_refused_value_says_what_the_control_holds_now() {
        let restored = refusal_result(9, Refusal::Rejected { restored: true });
        assert_eq!(restored.is_error, Some(true));
        let text = format!("{restored:?}");
        assert!(text.contains("previous value was put back"), "{text}");
        assert!(text.contains("\"write_not_applied\""), "{text}");
        assert!(text.contains("\"not_applied\""), "{text}");
        // write_not_applied means nothing changed: an emptied field says so
        // with its own code.
        let cleared = format!(
            "{:?}",
            refusal_result(9, Refusal::Rejected { restored: false })
        );
        assert!(cleared.contains("It is now empty"), "{cleared}");
        assert!(cleared.contains("\"write_cleared\""), "{cleared}");
        let range = format!(
            "{:?}",
            refusal_result(
                4,
                Refusal::OutOfRange {
                    min: 0.0,
                    max: 100.0
                }
            )
        );
        assert!(
            range.contains("the value is outside the range of element [4] (0 to 100)"),
            "{range}"
        );
        assert!(!range.contains("150"), "{range}");
        assert!(range.contains("\"write_not_applied\""), "{range}");
        let short = format!(
            "{:?}",
            refusal_result(4, Refusal::SteppedShort { now: "17".into() })
        );
        assert!(short.contains("It now reads 17"), "{short}");
        assert!(short.contains("\"value_not_reached\""), "{short}");
        assert!(short.contains("\"partial\""), "{short}");
    }

    #[test]
    fn stepping_is_refused_outside_a_real_range_and_knows_when_it_moved() {
        assert_eq!(
            outside_range(150.0, Some(0.0), Some(100.0)),
            Some((0.0, 100.0))
        );
        assert_eq!(
            outside_range(-1.0, Some(0.0), Some(100.0)),
            Some((0.0, 100.0))
        );
        assert_eq!(outside_range(100.0, Some(0.0), Some(100.0)), None);
        // Chrome's number field without limits reports 0 to 0.
        assert_eq!(outside_range(150.0, Some(0.0), Some(0.0)), None);
        assert_eq!(outside_range(150.0, None, Some(100.0)), None);
        assert!(moved(Some("10"), "17"));
        assert!(!moved(Some("10"), "10.0"));
        assert!(!moved(None, "17"));
    }

    #[test]
    fn a_web_number_field_reads_back_its_number() {
        // Chrome reads a number field's value back as a CFNumber: "42" for
        // "42", 100 for "1e2".
        assert_eq!(
            classify_write(Some("5"), Some("42"), "42", true),
            (Some(true), Some(true))
        );
        assert_eq!(
            classify_write(Some("5"), Some("100"), "1e2", true),
            (Some(true), Some(true))
        );
        assert_eq!(
            classify_write(Some("5"), Some(""), "42", true),
            (Some(false), Some(true))
        );
    }

    #[test]
    fn text_fields_take_numeric_looking_values_as_text() {
        for role in [
            "AXTextField",
            "AXTextArea",
            "AXComboBox",
            "AXSearchField",
            "AXSecureTextField",
        ] {
            assert!(takes_text(role), "{role}");
        }
        for role in ["AXSlider", "AXIncrementor", "AXStepper", "AXValueIndicator"] {
            assert!(!takes_text(role), "{role}");
        }
    }

    #[test]
    fn a_choice_through_an_option_names_its_pop_up_by_title_or_description() {
        assert_eq!(
            popup_option_subject("Microphone", None, 83),
            "the AXPopUpButton \"Microphone\" of menu item [83]"
        );
        // An AppKit pop-up labelled only for accessibility has no title.
        assert_eq!(
            popup_option_subject("", Some("Size"), 4),
            "the AXPopUpButton \"Size\" of menu item [4]"
        );
        assert_eq!(
            popup_option_subject(" ", Some(" "), 4),
            "the AXPopUpButton of menu item [4]"
        );
    }

    #[test]
    fn a_native_combo_box_is_confirmed_once_it_shows_a_new_value() {
        assert!(confirms_combo_box(
            "AXComboBox",
            false,
            Some(true),
            Some(true)
        ));
        // Web content, an unchanged or unconfirmed value, or another role:
        // nothing more is sent.
        assert!(!confirms_combo_box(
            "AXComboBox",
            true,
            Some(true),
            Some(true)
        ));
        assert!(!confirms_combo_box(
            "AXComboBox",
            false,
            Some(true),
            Some(false)
        ));
        assert!(!confirms_combo_box(
            "AXComboBox",
            false,
            Some(false),
            Some(true)
        ));
        assert!(!confirms_combo_box("AXComboBox", false, None, None));
        assert!(!confirms_combo_box(
            "AXTextField",
            false,
            Some(true),
            Some(true)
        ));
    }

    #[test]
    fn a_listed_file_name_is_a_file_name_cell() {
        let url = Some("file:///Users/me/lab/charlie.bin");
        assert!(is_file_name_cell(Some("charlie.bin"), url, Some(false)));
        assert!(is_file_name_cell(Some("charlie.bin"), url, None));
    }

    #[test]
    fn a_finder_rename_publishes_a_confirmed_system_api_record() {
        let record = super::rename_record();
        assert!(record.validate().is_ok());
        let path = std::path::Path::new("/tmp/a.txt");
        let ok = super::finder_rename_result(7, 42, path, "b.txt", Ok(Ok("/tmp/b.txt".into())));
        assert_eq!(ok.is_error, None);
        assert!(ok.action_record.is_some());
        let refused = super::finder_rename_result(
            7,
            42,
            path,
            "b.txt",
            Ok(Err(crate::apple_events::ScriptRefusal {
                code: "automation_denied",
                reason: "off".into(),
            })),
        );
        assert_eq!(refused.is_error, Some(true));
        let data = refused.structured_content.unwrap();
        assert_eq!(data["code"], "file_name_needs_rename");
        assert_eq!(data["cause"], "automation_denied");
        let refused = super::finder_rename_result(
            7,
            42,
            path,
            "b.txt",
            Ok(Err(crate::apple_events::ScriptRefusal {
                code: "automation_consent_required",
                reason: "Grant Finder access in System Settings > Privacy & Security > Automation"
                    .into(),
            })),
        );
        assert_eq!(refused.is_error, Some(true));
        let data = refused.structured_content.unwrap();
        assert_eq!(data["code"], "automation_consent_required");
        assert_eq!(data["cause"], "automation_consent_required");
        assert_eq!(data["effect"], "refused");
        assert_eq!(
            data["reason"],
            "Grant Finder access in System Settings > Privacy & Security > Automation"
        );
    }

    #[test]
    fn rename_editor_and_ordinary_fields_stay_writable() {
        let url = Some("file:///Users/me/lab/charlie.bin");
        // Finder's inline rename editor is focused while editing.
        assert!(!is_file_name_cell(Some("charlie.bin"), url, Some(true)));
        // A plain text field names no file.
        assert!(!is_file_name_cell(None, None, Some(false)));
        assert!(!is_file_name_cell(Some(""), url, Some(false)));
        assert!(!is_file_name_cell(Some("charlie.bin"), None, Some(false)));
        assert!(!is_file_name_cell(
            Some("page"),
            Some("https://example.com/page"),
            None
        ));
    }

    #[test]
    fn get_info_name_field_is_refused_and_its_neighbours_are_not() {
        const FINDER: Option<&str> = Some("com.apple.finder");
        // (bundle id, role, AXIdentifier, AXFocused, refused). Identifiers are
        // the ones Finder reported on macOS 26.4.
        let cases = [
            (FINDER, "AXTextField", Some("Name"), Some(false), true),
            (FINDER, "AXTextField", Some("Name"), None, true),
            // A real click starts an edit session; Return then commits an
            // AXValue write, so the focused field stays writable.
            (FINDER, "AXTextField", Some("Name"), Some(true), false),
            // The "Name & Extension" disclosure triangle shares the identifier.
            (FINDER, "AXDisclosureTriangle", Some("Name"), None, false),
            // Tags field, list inline rename editor, list name cell.
            (FINDER, "AXTextField", Some("_NS:34"), None, false),
            (
                FINDER,
                "AXTextField",
                Some("ShrinkToFit Text Field"),
                Some(true),
                false,
            ),
            (FINDER, "AXTextField", None, Some(false), false),
            (FINDER, "AXTextArea", Some("Comments"), None, false),
            // The same field shape in another app.
            (
                Some("com.example.notes"),
                "AXTextField",
                Some("Name"),
                None,
                false,
            ),
            (None, "AXTextField", Some("Name"), None, false),
        ];
        for (bundle, role, identifier, focused, refused) in cases {
            assert_eq!(
                is_get_info_name_field(bundle, Some(role), identifier, focused),
                refused,
                "{bundle:?} {role} {identifier:?} {focused:?}"
            );
        }
    }

    #[test]
    fn get_info_refusal_names_the_foreground_route() {
        let result = file_name_needs_rename(7, 42, GET_INFO_RENAME_ROUTE);
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "file_name_needs_rename");
        let reason = data["reason"].as_str().unwrap();
        for needed in [
            "Get Info",
            "nothing was written",
            "screenshot pixels",
            "capture_id",
            "cmd+a",
            "type_text",
            "return",
            "delivery_mode:\"foreground\"",
        ] {
            assert!(reason.contains(needed), "missing {needed:?}: {reason}");
        }
    }

    #[test]
    fn an_unchanged_read_back_is_not_applied_but_an_idempotent_one_is_fine() {
        // Read-back still shows the old value: not applied.
        let (verified, changed) =
            classify_write(Some("pending"), Some("pending"), "matched", false);
        assert!(write_not_applied(verified, changed));
        // Already held the requested value: idempotent, applied.
        let (verified, changed) =
            classify_write(Some("matched"), Some("matched"), "matched", false);
        assert!(!write_not_applied(verified, changed));
        // The app reformatted the value: it moved, so it is not "not applied".
        let (verified, changed) = classify_write(Some(""), Some("1,248.60"), "1248.6", false);
        assert!(!write_not_applied(verified, changed));
        // Unreadable before or after: cannot tell.
        let (verified, changed) = classify_write(None, Some("x"), "y", false);
        assert!(!write_not_applied(verified, changed));
        let refusal = not_applied_result(4, true);
        assert_eq!(refusal.is_error, Some(true));
        let data = refusal.structured_content.unwrap();
        assert_eq!(data["code"], "write_not_applied");
        assert_eq!(data["effect"], "not_applied");
    }

    #[test]
    fn file_name_refusal_names_the_rename_route() {
        let result = file_name_needs_rename(7, 42, LIST_RENAME_ROUTE);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "file_name_needs_rename");
        assert_eq!(data["effect"], "refused");
        assert_eq!(
            (data["pid"].as_i64(), data["window_id"].as_u64()),
            (Some(7), Some(42))
        );
        let reason = data["reason"].as_str().unwrap();
        for needed in [
            "never the file",
            "nothing was written",
            "return",
            "cmd+a",
            "type_text",
            "desktop",
        ] {
            assert!(reason.contains(needed), "missing {needed:?}: {reason}");
        }
    }

    #[test]
    fn a_calc_cell_write_publishes_a_background_key_record() {
        use cua_driver_core::action_record::ActionEffect;
        assert_eq!(calc_cell_record(true).effect, ActionEffect::Confirmed);
        assert_eq!(calc_cell_record(false).effect, ActionEffect::Unverifiable);
    }

    #[test]
    fn unreadable_value_reports_neither_verified_nor_changed() {
        // AXValue is not exposed: the write can be neither confirmed nor denied,
        // so the tool must not claim success on the return code alone.
        assert_eq!(
            classify_write(Some("old"), None, "new", false),
            (None, None)
        );
    }

    #[test]
    fn matching_read_back_verifies_the_write() {
        assert_eq!(
            classify_write(Some("old"), Some("new"), "new", false),
            (Some(true), Some(true))
        );
    }

    #[test]
    fn echoed_but_wrong_value_fails_verification() {
        // Web content behind an AXWebArea accepts the write and echoes a value
        // the renderer never took. A success return code must not be reported
        // as a verified write.
        assert_eq!(
            classify_write(Some("old"), Some("old"), "new", false),
            (Some(false), Some(false))
        );
    }

    #[test]
    fn idempotent_write_is_verified_but_unchanged() {
        assert_eq!(
            classify_write(Some("same"), Some("same"), "same", false),
            (Some(true), Some(false))
        );
    }

    #[test]
    fn numeric_controls_compare_numerically() {
        // AXSlider reports "25.0" for a requested "25".
        assert_eq!(
            classify_write(Some("10"), Some("25.000000001"), "25", true),
            (Some(true), Some(true))
        );
    }

    #[test]
    fn numeric_text_is_not_normalised_on_a_text_target() {
        assert_eq!(
            classify_write(Some("old"), Some("7"), "007", false),
            (Some(false), Some(true))
        );
    }

    #[test]
    fn missing_before_still_verifies_numeric_after() {
        assert_eq!(
            classify_write(None, Some("25.0"), "25", true),
            (Some(true), None)
        );
    }

    #[test]
    fn a_field_that_keeps_its_value_settles_after_the_quiet_period() {
        let t0 = std::time::Instant::now();
        let mut settle = FieldSettle::new(Some("hello".into()), t0);
        assert!(!settle.observe(t0 + Duration::from_millis(25), Some("hello")));
        assert!(!settle.observe(t0 + Duration::from_millis(125), Some("hello")));
        assert!(settle.can_settle());
        assert!(settle.observe(t0 + FIELD_QUIET, Some("hello")));
    }

    #[test]
    fn a_field_that_changes_after_the_write_never_settles() {
        let t0 = std::time::Instant::now();
        let mut settle = FieldSettle::new(Some("hello".into()), t0);
        assert!(!settle.observe(t0 + Duration::from_millis(50), Some("HELLO")));
        // Changing back does not restart the clock: the field is not quiet.
        assert!(!settle.observe(t0 + Duration::from_millis(400), Some("hello")));
    }

    #[test]
    fn an_unreadable_or_unknown_field_never_settles() {
        let t0 = std::time::Instant::now();
        let mut lost = FieldSettle::new(Some("hello".into()), t0);
        assert!(!lost.observe(t0 + Duration::from_millis(50), None));
        assert!(!lost.observe(t0 + Duration::from_millis(400), Some("hello")));
        assert!(!lost.can_settle());
        let mut unknown = FieldSettle::new(None, t0);
        assert!(!unknown.observe(t0 + Duration::from_millis(400), None));
    }

    #[test]
    fn web_content_ax_echo_is_never_reported_as_verified() {
        let mut outcome = SetValueOutcome {
            detail: "Set value.".to_owned(),
            value: None,
            verified: Some(true),
            changed: Some(true),
            not_applied: false,
            document_edited: None,
            refusal: None,
        };
        apply_surface_trust(&mut outcome, true);
        assert_eq!(outcome.verified, Some(false));
        assert_eq!(outcome.changed, None);
        assert!(outcome.detail.contains("not trusted for web content"));
    }

    #[test]
    fn native_read_back_remains_trusted() {
        let mut outcome = SetValueOutcome {
            detail: "Set value.".to_owned(),
            value: None,
            verified: Some(true),
            changed: Some(true),
            not_applied: false,
            document_edited: None,
            refusal: None,
        };
        apply_surface_trust(&mut outcome, false);
        assert_eq!(outcome.verified, Some(true));
        assert_eq!(outcome.changed, Some(true));
        assert_eq!(outcome.detail, "Set value.");
    }

    #[test]
    fn unverified_result_does_not_keep_a_success_checkmark() {
        let mut outcome = SetValueOutcome {
            detail: "✅ Set AXValue on [4] AXTextField.".to_owned(),
            value: None,
            verified: Some(false),
            changed: Some(false),
            not_applied: false,
            document_edited: None,
            refusal: None,
        };
        apply_verification_label(&mut outcome);
        assert_eq!(
            outcome.detail,
            "📨 Sent (unverified) AXValue on [4] AXTextField."
        );
    }
}
