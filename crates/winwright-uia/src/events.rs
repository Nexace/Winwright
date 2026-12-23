//! UI Automation event subscriptions (spec §16). Handlers run on UIA's own threads, so they
//! only bump a counter: no UIA calls, no locks, no allocation. Waits and diffing treat a bump as
//! "look again", never as proof; if any subscription fails, callers fall back to a full walk.
//! Subscriptions are added and removed on the worker thread.

use std::sync::Arc;

use tokio::sync::watch;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;
use windows::core::{Interface, Ref, implement};

/// Properties whose changes invalidate a cached snapshot tree.
const WATCHED_PROPERTIES: &[UIA_PROPERTY_ID] = &[
    UIA_NamePropertyId,
    UIA_ValueValuePropertyId,
    UIA_ToggleToggleStatePropertyId,
    UIA_ExpandCollapseExpandCollapseStatePropertyId,
    UIA_SelectionItemIsSelectedPropertyId,
    UIA_IsEnabledPropertyId,
    UIA_IsOffscreenPropertyId,
    UIA_HasKeyboardFocusPropertyId,
];

#[implement(
    IUIAutomationEventHandler,
    IUIAutomationFocusChangedEventHandler,
    IUIAutomationStructureChangedEventHandler,
    IUIAutomationPropertyChangedEventHandler
)]
struct Notifier {
    tx: Arc<watch::Sender<u64>>,
}

impl Notifier {
    fn bump(&self) {
        self.tx.send_modify(|n| *n = n.wrapping_add(1));
    }
}

impl IUIAutomationEventHandler_Impl for Notifier_Impl {
    fn HandleAutomationEvent(
        &self,
        _sender: Ref<IUIAutomationElement>,
        _event: UIA_EVENT_ID,
    ) -> windows::core::Result<()> {
        self.bump();
        Ok(())
    }
}

impl IUIAutomationFocusChangedEventHandler_Impl for Notifier_Impl {
    fn HandleFocusChangedEvent(
        &self,
        _sender: Ref<IUIAutomationElement>,
    ) -> windows::core::Result<()> {
        self.bump();
        Ok(())
    }
}

impl IUIAutomationStructureChangedEventHandler_Impl for Notifier_Impl {
    fn HandleStructureChangedEvent(
        &self,
        _sender: Ref<IUIAutomationElement>,
        _changetype: StructureChangeType,
        _runtimeid: *const windows::Win32::System::Com::SAFEARRAY,
    ) -> windows::core::Result<()> {
        self.bump();
        Ok(())
    }
}

impl IUIAutomationPropertyChangedEventHandler_Impl for Notifier_Impl {
    fn HandlePropertyChangedEvent(
        &self,
        _sender: Ref<IUIAutomationElement>,
        _propertyid: UIA_PROPERTY_ID,
        _newvalue: &VARIANT,
    ) -> windows::core::Result<()> {
        self.bump();
        Ok(())
    }
}

/// Registers window-opened/closed, focus-changed, structure-changed, and key property-changed
/// handlers on the desktop subtree. Returns `true` only when every handler registered cleanly.
pub fn subscribe(
    automation: &IUIAutomation,
    root: &IUIAutomationElement,
    tx: Arc<watch::Sender<u64>>,
) -> bool {
    let notifier = Notifier { tx };
    let handler: IUIAutomationEventHandler = notifier.into();
    let Ok(focus) = handler.cast::<IUIAutomationFocusChangedEventHandler>() else {
        tracing::warn!("event notifier does not expose the focus interface");
        return false;
    };
    let Ok(structure) = handler.cast::<IUIAutomationStructureChangedEventHandler>() else {
        tracing::warn!("event notifier does not expose the structure interface");
        return false;
    };
    let Ok(property) = handler.cast::<IUIAutomationPropertyChangedEventHandler>() else {
        tracing::warn!("event notifier does not expose the property interface");
        return false;
    };
    let mut ok = true;
    for event in [
        UIA_Window_WindowOpenedEventId,
        UIA_Window_WindowClosedEventId,
    ] {
        // SAFETY: COM call on interfaces owned by the worker thread; `handler` lives until
        // `RemoveAllEventHandlers` in `unsubscribe`.
        let added = unsafe {
            automation.AddAutomationEventHandler(
                event,
                root,
                TreeScope_Subtree,
                None::<&IUIAutomationCacheRequest>,
                &handler,
            )
        };
        if let Err(err) = added {
            tracing::warn!(%err, event = event.0, "could not subscribe to UIA window events");
            ok = false;
        }
    }
    // SAFETY: as above.
    if let Err(err) = unsafe {
        automation.AddFocusChangedEventHandler(None::<&IUIAutomationCacheRequest>, &focus)
    } {
        tracing::warn!(%err, "could not subscribe to UIA focus events");
        ok = false;
    }
    // SAFETY: as above.
    if let Err(err) = unsafe {
        automation.AddStructureChangedEventHandler(
            root,
            TreeScope_Subtree,
            None::<&IUIAutomationCacheRequest>,
            &structure,
        )
    } {
        tracing::warn!(%err, "could not subscribe to UIA structure events");
        ok = false;
    }
    // SAFETY: as above; `WATCHED_PROPERTIES` is a static non-empty slice of property ids.
    if let Err(err) = unsafe {
        automation.AddPropertyChangedEventHandlerNativeArray(
            root,
            TreeScope_Subtree,
            None::<&IUIAutomationCacheRequest>,
            &property,
            WATCHED_PROPERTIES,
        )
    } {
        tracing::warn!(%err, "could not subscribe to UIA property events");
        ok = false;
    }
    ok
}

/// Removes every handler this client registered. Must run on the worker before COM teardown.
pub fn unsubscribe(automation: &IUIAutomation) {
    // SAFETY: COM call on the worker thread that registered the handlers.
    if let Err(err) = unsafe { automation.RemoveAllEventHandlers() } {
        tracing::warn!(%err, "RemoveAllEventHandlers failed");
    }
}
