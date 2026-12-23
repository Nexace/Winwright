//! The dedicated MTA thread that owns every UI Automation COM object (spec §5, ADR 0002).
//!
//! Commands arrive over a bounded channel and carry owned data plus a oneshot reply. Live
//! elements stay in `slots`, keyed by `ElementKey { worker_epoch, slot }`.

use std::collections::{BTreeMap, HashSet};
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetClassNameW, OBJID_CLIENT, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
    WM_GETOBJECT,
};
use windows::core::{BOOL, Interface};
use winwright_contracts::backend::{
    ElementKey, InspectTarget, TreeRoot, UiActionOutcome, UiInspection, UiNode, UiPatternAction,
    UiProps, UiTree, UiTreeRequest,
};
use winwright_contracts::element::{ControlRole, ExpandState, UiPattern};
use winwright_contracts::geometry::PhysicalPoint;
use winwright_contracts::{WinwrightError, WinwrightResult};

use crate::com::{ComApartment, platform};
use crate::patterns;
use crate::props::{cache_request, prune_early, read_props, read_value, skip_children};

/// HRESULT meaning "the element went away", which is expected mid-walk.
const UIA_E_ELEMENTNOTAVAILABLE_HR: i32 = UIA_E_ELEMENTNOTAVAILABLE as i32;

const MAX_SLOTS: usize = 50_000;
const MAX_ANCESTORS: usize = 48;

pub struct Deadline {
    pub at: Instant,
    pub cancel: CancellationToken,
}

pub enum Command {
    CaptureTree {
        request: UiTreeRequest,
        deadline: Deadline,
        reply: oneshot::Sender<WinwrightResult<UiTree>>,
    },
    Inspect {
        target: InspectTarget,
        deadline: Deadline,
        reply: oneshot::Sender<WinwrightResult<UiInspection>>,
    },
    Release {
        keys: Vec<ElementKey>,
    },
    Refresh {
        key: ElementKey,
        reply: oneshot::Sender<WinwrightResult<UiProps>>,
    },
    Execute {
        key: ElementKey,
        action: UiPatternAction,
        reply: oneshot::Sender<WinwrightResult<UiActionOutcome>>,
    },
    /// Listener count changed; the worker reconciles after every command anyway.
    SyncEvents,
}

/// On-demand UIA event listening: attached only while `listeners > 0`.
pub struct EventState {
    pub tx: Arc<tokio::sync::watch::Sender<u64>>,
    pub listeners: Arc<AtomicUsize>,
    pub complete: Arc<AtomicBool>,
    subscribed: bool,
}

impl EventState {
    pub fn new(
        tx: Arc<tokio::sync::watch::Sender<u64>>,
        listeners: Arc<AtomicUsize>,
        complete: Arc<AtomicBool>,
    ) -> Self {
        Self {
            tx,
            listeners,
            complete,
            subscribed: false,
        }
    }

    fn reconcile(&mut self, automation: &IUIAutomation, root: &IUIAutomationElement) {
        self.reconcile_with(
            |tx| crate::events::subscribe(automation, root, tx),
            || crate::events::unsubscribe(automation),
        );
    }

    /// Attaches or detaches to match the listener count. A partial subscription (some
    /// handlers failed to register) still counts as attached, so what did register is removed
    /// when the last listener leaves and is never registered twice meanwhile; `complete` stays
    /// `false` so diffing falls back to a full re-walk.
    fn reconcile_with(
        &mut self,
        subscribe: impl FnOnce(Arc<tokio::sync::watch::Sender<u64>>) -> bool,
        unsubscribe: impl FnOnce(),
    ) {
        let want = self.listeners.load(Ordering::Acquire) > 0;
        if want && !self.subscribed {
            let complete = subscribe(Arc::clone(&self.tx));
            self.complete.store(complete, Ordering::Release);
            self.subscribed = true;
            tracing::debug!(complete, "UIA events attached");
        } else if !want && self.subscribed {
            self.complete.store(false, Ordering::Release);
            unsubscribe();
            self.subscribed = false;
            tracing::debug!("UIA events detached");
        }
    }
}

/// Live elements by slot. Slot numbers only grow within an epoch, so a stale key can never
/// alias a newer element.
struct Slots<T> {
    epoch: u64,
    next: u64,
    live: BTreeMap<u64, T>,
}

impl<T> Slots<T> {
    fn new(epoch: u64) -> Self {
        Self {
            epoch,
            next: 0,
            live: BTreeMap::new(),
        }
    }

    fn store(&mut self, value: T) -> ElementKey {
        self.next += 1;
        self.live.insert(self.next, value);
        while self.live.len() > MAX_SLOTS {
            self.live.pop_first();
        }
        ElementKey {
            worker_epoch: self.epoch,
            slot: self.next,
        }
    }

    fn get(&self, key: ElementKey) -> WinwrightResult<&T> {
        if key.worker_epoch != self.epoch {
            return Err(WinwrightError::ElementStale {
                reference: format!("slot {}", key.slot),
                reason: "the automation worker restarted".into(),
            });
        }
        self.live
            .get(&key.slot)
            .ok_or_else(|| WinwrightError::ElementStale {
                reference: format!("slot {}", key.slot),
                reason: "the element handle was released".into(),
            })
    }

    /// Updates a slot that `get` just returned.
    fn replace(&mut self, key: ElementKey, value: T) {
        if key.worker_epoch == self.epoch && key.slot <= self.next {
            self.live.insert(key.slot, value);
        }
    }

    fn release(&mut self, keys: &[ElementKey]) {
        for key in keys.iter().filter(|k| k.worker_epoch == self.epoch) {
            self.live.remove(&key.slot);
        }
    }

    /// Every slot stored after this call is numbered above the returned mark.
    fn mark(&self) -> u64 {
        self.next
    }

    /// Releases every slot stored since `mark`, e.g. by a walk that failed half-way and whose
    /// keys therefore never reach a caller.
    fn release_since(&mut self, mark: u64) {
        drop(self.live.split_off(&(mark + 1)));
    }

    fn len(&self) -> usize {
        self.live.len()
    }
}

struct Worker {
    automation: IUIAutomation,
    /// Element + its control-view children, for walking.
    cache_children: IUIAutomationCacheRequest,
    /// Element only, for inspect and ancestor chains.
    cache_element: IUIAutomationCacheRequest,
    walker: IUIAutomationTreeWalker,
    root: IUIAutomationElement,
    slots: Slots<IUIAutomationElement>,
}

pub fn run(
    epoch: u64,
    mut rx: mpsc::Receiver<Command>,
    ready: std::sync::mpsc::Sender<WinwrightResult<()>>,
    mut events: EventState,
) {
    // Drop order matters: `_apartment` is declared first so it is dropped after `worker`.
    let _apartment = match ComApartment::init_mta() {
        Ok(a) => a,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let mut worker = match Worker::new(epoch) {
        Ok(w) => w,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    tracing::debug!(epoch, "UIA worker ready");

    while let Some(command) = rx.blocking_recv() {
        match command {
            Command::CaptureTree {
                request,
                deadline,
                reply,
            } => {
                let result = worker.capture(&request, &deadline);
                if let Err(Ok(tree)) = reply.send(result) {
                    // Caller gave up (cancel/timeout): free the slots it will never use.
                    let mut keys = Vec::new();
                    collect_keys(&tree.root, &mut keys);
                    worker.release(&keys);
                }
            }
            Command::Inspect {
                target,
                deadline,
                reply,
            } => {
                let result = worker.inspect(target, &deadline);
                if let Err(Ok(inspection)) = reply.send(result) {
                    worker.release(&[inspection.key]);
                }
            }
            Command::Release { keys } => worker.release(&keys),
            // A caller that gave up (an emergency stop, a timeout) while this waited in the queue
            // must not have its action done after all.
            Command::Refresh { key, reply } if !reply.is_closed() => {
                let _ = reply.send(worker.refresh(key));
            }
            Command::Execute { key, action, reply } if !reply.is_closed() => {
                let _ = reply.send(worker.execute(key, &action));
            }
            Command::Refresh { .. } | Command::Execute { .. } => {}
            Command::SyncEvents => {}
        }
        events.reconcile(&worker.automation, &worker.root);
    }
    tracing::debug!(epoch, slots = worker.slots.len(), "UIA worker stopping");
    // Handlers must be removed on this thread before the apartment is torn down.
    events.listeners.store(0, Ordering::Release);
    events.reconcile(&worker.automation, &worker.root);
}

fn collect_keys(node: &UiNode, out: &mut Vec<ElementKey>) {
    out.push(node.key);
    for child in &node.children {
        collect_keys(child, out);
    }
}

fn is_gone(err: &windows::core::Error) -> bool {
    err.code().0 == UIA_E_ELEMENTNOTAVAILABLE_HR
}

/// Error for re-caching a stored element: `ELEMENT_STALE` when it went away.
fn rebuild_error(key: ElementKey, err: &windows::core::Error) -> WinwrightError {
    if is_gone(err) {
        WinwrightError::ElementStale {
            reference: format!("slot {}", key.slot),
            reason: "the element no longer exists".into(),
        }
    } else {
        platform("BuildUpdatedCache", err)
    }
}

struct Walk<'a> {
    request: &'a UiTreeRequest,
    deadline: &'a Deadline,
    count: u32,
    truncated: bool,
    /// Runtime ids already captured. Some providers expose cycles (an expanded Win32 combo
    /// box lists its own top-level window as a child) or the same element twice.
    seen: HashSet<Vec<i32>>,
}

impl Walk<'_> {
    /// Cancellation aborts; the deadline only stops the walk and marks the tree truncated.
    fn should_stop(&mut self) -> WinwrightResult<bool> {
        if self.deadline.cancel.is_cancelled() {
            return Err(WinwrightError::Cancelled);
        }
        if self.count >= self.request.max_nodes || Instant::now() >= self.deadline.at {
            self.truncated = true;
            return Ok(true);
        }
        Ok(false)
    }
}

impl Worker {
    fn new(epoch: u64) -> WinwrightResult<Self> {
        // SAFETY: COM is initialized on this thread (MTA); all interfaces stay on it.
        unsafe {
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                    .or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER))
                    .map_err(|e| WinwrightError::BackendUnavailable {
                        backend: "UIAutomation".into(),
                        reason: format!("CoCreateInstance failed: {e}"),
                    })?;
            if let Ok(a2) = automation.cast::<IUIAutomation2>() {
                // Bound how long one hung provider can stall the worker.
                let _ = a2.SetConnectionTimeout(2_000);
                let _ = a2.SetTransactionTimeout(5_000);
            }
            let cache_children = cache_request(
                &automation,
                TreeScope(TreeScope_Element.0 | TreeScope_Children.0),
                false,
            )?;
            let cache_element = cache_request(&automation, TreeScope_Element, true)?;
            let walker = automation
                .ControlViewWalker()
                .map_err(|e| platform("ControlViewWalker", &e))?;
            let root = automation
                .GetRootElement()
                .map_err(|e| platform("GetRootElement", &e))?;
            Ok(Self {
                automation,
                cache_children,
                cache_element,
                walker,
                root,
                slots: Slots::new(epoch),
            })
        }
    }

    fn store(&mut self, el: IUIAutomationElement) -> ElementKey {
        self.slots.store(el)
    }

    fn slot(&self, key: ElementKey) -> WinwrightResult<&IUIAutomationElement> {
        self.slots.get(key)
    }

    fn release(&mut self, keys: &[ElementKey]) {
        self.slots.release(keys);
    }

    /// Fresh properties for a stored element; the slot keeps the updated element.
    fn fresh(&mut self, key: ElementKey) -> WinwrightResult<(IUIAutomationElement, UiProps)> {
        let el = self.slot(key)?.clone();
        // SAFETY: COM call on an element owned by this thread.
        let fresh = unsafe { el.BuildUpdatedCache(&self.cache_element) }
            .map_err(|e| patterns::action_error("refresh", &format!("slot {}", key.slot), &e))?;
        let mut props = read_props(&fresh, true);
        read_value(&fresh, &mut props);
        self.slots.replace(key, fresh.clone());
        Ok((fresh, props))
    }

    fn refresh(&mut self, key: ElementKey) -> WinwrightResult<UiProps> {
        self.fresh(key).map(|(_, props)| props)
    }

    fn execute(
        &mut self,
        key: ElementKey,
        action: &UiPatternAction,
    ) -> WinwrightResult<UiActionOutcome> {
        let (el, props) = self.fresh(key)?;
        let mut output = patterns::execute(&el, &props, action)?;
        if matches!(action, UiPatternAction::ClickablePoint)
            && matches!(props.role, ControlRole::ListItem | ControlRole::DataItem)
            && let Some(point) = self.explorer_row_point(&el, &props)
        {
            output.point = Some(point);
        }
        // Read-only operations report the state we already have; mutating ones re-read.
        let props_after = match action {
            UiPatternAction::GetText { .. } | UiPatternAction::ClickablePoint => Some(props),
            // SAFETY: COM call on an element owned by this thread.
            _ => unsafe { el.BuildUpdatedCache(&self.cache_element) }
                .ok()
                .map(|updated| {
                    let mut p = read_props(&updated, true);
                    read_value(&updated, &mut p);
                    self.slots.replace(key, updated);
                    p
                }),
        };
        Ok(UiActionOutcome {
            props_after,
            text: output.text,
            point: output.point,
        })
    }

    /// For Explorer/details-view rows, resolves a click point in the Name column instead of
    /// the row center.
    fn explorer_row_point(
        &self,
        el: &IUIAutomationElement,
        props: &UiProps,
    ) -> Option<PhysicalPoint> {
        let looks_wide = props
            .bounds
            .is_some_and(|b| b.width() >= 250 && b.height() <= 64);
        if !looks_wide && !props.class_name.eq_ignore_ascii_case("UIItem") {
            return None;
        }
        // SAFETY: COM calls on a live element owned by this thread.
        let cached = unsafe { el.BuildUpdatedCache(&self.cache_children) }.ok()?;
        // SAFETY: reads the client-side cache of a live element owned by this thread.
        let children = unsafe { cached.GetCachedChildren() }.ok()?;
        // SAFETY: reads length from the cached element array owned by this thread.
        let len = unsafe { children.Length() }.unwrap_or(0).max(0) as usize;
        if len == 0 {
            return None;
        }
        let mut name_cell = None;
        let mut details_cells = 0usize;
        for i in 0..len.min(32) {
            // SAFETY: index is within `Length()`.
            let Ok(child) = (unsafe { children.GetElement(i as i32) }) else {
                continue;
            };
            let cp = read_props(&child, false);
            if cp
                .automation_id
                .eq_ignore_ascii_case("System.ItemNameDisplay")
                || cp.name.eq_ignore_ascii_case("Name")
            {
                name_cell = cp.bounds;
                if name_cell.is_some() {
                    break;
                }
            }
            if cp.has_pattern(UiPattern::GridItem)
                || cp.has_pattern(UiPattern::TableItem)
                || cp.automation_id.eq_ignore_ascii_case("System.DateModified")
                || cp.name.eq_ignore_ascii_case("Date modified")
            {
                details_cells += 1;
            }
        }
        patterns::row_click_point(
            props.bounds,
            name_cell,
            details_cells >= 2 || props.class_name.eq_ignore_ascii_case("UIItem"),
        )
    }

    fn capture(&mut self, request: &UiTreeRequest, deadline: &Deadline) -> WinwrightResult<UiTree> {
        if deadline.cancel.is_cancelled() {
            return Err(WinwrightError::Cancelled);
        }
        let chromium_hwnd = match request.root {
            TreeRoot::Window(hwnd) => {
                let h = HWND(hwnd as usize as *mut c_void);
                is_chromium_window(h).then_some(h)
            }
            _ => None,
        };
        let mut tree = self.capture_once(request, deadline)?;
        if let Some(hwnd) = chromium_hwnd
            && needs_chromium_wake(&tree)
        {
            wake_chromium_accessibility(hwnd);
            for delay_ms in [150u64, 250, 350] {
                if deadline.cancel.is_cancelled() || Instant::now() >= deadline.at {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                if deadline.cancel.is_cancelled() || Instant::now() >= deadline.at {
                    break;
                }
                let old_keys = {
                    let mut ks = Vec::new();
                    collect_keys(&tree.root, &mut ks);
                    ks
                };
                match self.capture_once(request, deadline) {
                    Ok(next) => {
                        self.release(&old_keys);
                        tree = next;
                        if !needs_chromium_wake(&tree) {
                            break;
                        }
                    }
                    Err(WinwrightError::Cancelled) => {
                        self.release(&old_keys);
                        return Err(WinwrightError::Cancelled);
                    }
                    Err(_) => break,
                }
            }
        }
        Ok(tree)
    }

    fn capture_once(
        &mut self,
        request: &UiTreeRequest,
        deadline: &Deadline,
    ) -> WinwrightResult<UiTree> {
        // SAFETY: COM calls on interfaces owned by this thread.
        let root = unsafe {
            match request.root {
                TreeRoot::Window(hwnd) => self
                    .automation
                    .ElementFromHandleBuildCache(
                        HWND(hwnd as usize as *mut c_void),
                        &self.cache_children,
                    )
                    .map_err(|e| {
                        tracing::debug!(%e, hwnd, "ElementFromHandle failed");
                        WinwrightError::WindowNotFound {
                            query: format!("hwnd={hwnd:#x}"),
                        }
                    })?,
                TreeRoot::Element(key) => self
                    .slot(key)?
                    .BuildUpdatedCache(&self.cache_children)
                    .map_err(|e| rebuild_error(key, &e))?,
                TreeRoot::Desktop => self
                    .automation
                    .GetRootElementBuildCache(&self.cache_children)
                    .map_err(|e| platform("GetRootElementBuildCache", &e))?,
            }
        };
        let mut walk = Walk {
            request,
            deadline,
            count: 0,
            truncated: false,
            seen: HashSet::new(),
        };
        let mark = self.slots.mark();
        let root = self
            .walk(root, None, 0, false, &mut walk)
            .inspect_err(|_| {
                // A cancelled or failed walk drops its partial tree: free the slots it stored.
                self.slots.release_since(mark);
            })?;
        Ok(UiTree {
            root,
            node_count: walk.count,
            truncated: walk.truncated,
        })
    }

    /// `el` must carry cached properties (and cached children, if it will be descended).
    /// `known`: the element's properties when the caller has just read them (each is a set of
    /// cross-process calls, so they are not read twice).
    fn walk(
        &mut self,
        el: IUIAutomationElement,
        known: Option<UiProps>,
        depth: u32,
        in_expanded_popup: bool,
        walk: &mut Walk,
    ) -> WinwrightResult<UiNode> {
        let mut props = known.unwrap_or_else(|| read_props(&el, false));
        read_value(&el, &mut props);
        walk.count += 1;
        if !props.runtime_id.is_empty() {
            walk.seen.insert(props.runtime_id.clone());
        }
        let child_expanded_popup = (props.expand_state == Some(ExpandState::Expanded)
            && matches!(
                props.role,
                ControlRole::ComboBox | ControlRole::List | ControlRole::Menu
            ))
            || (in_expanded_popup && matches!(props.role, ControlRole::List | ControlRole::Menu));
        let descend = !skip_children(props.role);
        let key = self.store(el.clone());
        let mut node = UiNode {
            key,
            props,
            children: Vec::new(),
            children_total: 0,
        };
        if !descend {
            return Ok(node);
        }
        // SAFETY: reads the client-side cache of a live element owned by this thread.
        let Some(children) = (unsafe { el.GetCachedChildren() }).ok() else {
            return Ok(node);
        };
        // SAFETY: as above.
        let len = unsafe { children.Length() }.unwrap_or(0).max(0) as u32;
        node.children_total = len;
        if len == 0 {
            return Ok(node);
        }
        if depth + 1 >= walk.request.max_depth {
            walk.truncated = true;
            return Ok(node);
        }
        for i in 0..len.min(walk.request.max_children) {
            if walk.should_stop()? {
                break;
            }
            // SAFETY: index is within `Length()`; the array is owned by this thread.
            let Ok(child) = (unsafe { children.GetElement(i as i32) }) else {
                continue;
            };
            let child_props = read_props(&child, false);
            if prune_early(
                &child_props,
                walk.request.include_offscreen,
                child_expanded_popup,
            ) {
                continue;
            }
            if !child_props.runtime_id.is_empty() && walk.seen.contains(&child_props.runtime_id) {
                continue;
            }
            // Children at the depth limit are cached too: only their child count tells the
            // walk whether the limit cut anything off (reported as `truncated`).
            let child = if skip_children(child_props.role) {
                child
            } else {
                // SAFETY: one cross-process call caching the child's own children.
                match unsafe { child.BuildUpdatedCache(&self.cache_children) } {
                    Ok(c) => c,
                    Err(e) if is_gone(&e) => {
                        continue;
                    }
                    Err(e) => {
                        tracing::debug!(%e, "BuildUpdatedCache failed; keeping cached child");
                        child
                    }
                }
            };
            node.children.push(self.walk(
                child,
                Some(child_props),
                depth + 1,
                child_expanded_popup,
                walk,
            )?);
        }
        // `children_total` is the provider's own count (offscreen and uncaptured included);
        // only the node budget, depth limit, or deadline mark the whole tree truncated.
        node.children_total = len;
        Ok(node)
    }

    fn inspect(
        &mut self,
        target: InspectTarget,
        deadline: &Deadline,
    ) -> WinwrightResult<UiInspection> {
        if deadline.cancel.is_cancelled() {
            return Err(WinwrightError::Cancelled);
        }
        // SAFETY: COM calls on interfaces owned by this thread.
        let el = unsafe {
            match target {
                InspectTarget::Point(p) => self
                    .automation
                    .ElementFromPointBuildCache(POINT { x: p.x, y: p.y }, &self.cache_element)
                    .map_err(|e| platform("ElementFromPoint", &e))?,
                InspectTarget::Focused => self
                    .automation
                    .GetFocusedElementBuildCache(&self.cache_element)
                    .map_err(|e| platform("GetFocusedElement", &e))?,
                InspectTarget::Element(key) => self
                    .slot(key)?
                    .BuildUpdatedCache(&self.cache_element)
                    .map_err(|e| rebuild_error(key, &e))?,
            }
        };
        let mut props = read_props(&el, true);
        read_value(&el, &mut props);

        let mut ancestors = Vec::new();
        let mut current = el.clone();
        while ancestors.len() < MAX_ANCESTORS && Instant::now() < deadline.at {
            // SAFETY: COM calls on interfaces owned by this thread.
            let parent = match unsafe {
                self.walker
                    .GetParentElementBuildCache(&current, &self.cache_element)
            } {
                Ok(p) => p,
                Err(_) => break,
            };
            // SAFETY: as above.
            let is_root = unsafe { self.automation.CompareElements(&parent, &self.root) }
                .map(|b| b.as_bool())
                .unwrap_or(true);
            if is_root {
                break;
            }
            ancestors.push(read_props(&parent, true));
            current = parent;
        }
        ancestors.reverse();
        let key = self.store(el);
        Ok(UiInspection {
            key,
            props,
            ancestors,
        })
    }
}

fn hwnd_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: `buf` is a writable buffer of length 256.
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn window_process_name(hwnd: HWND) -> String {
    let mut pid: u32 = 0;
    // SAFETY: reads the owning process id into a local u32.
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return String::new();
    }
    // SAFETY: opens the process only for its image name and closes the handle immediately.
    let Ok(proc_handle) = (unsafe {
        windows::Win32::System::Threading::OpenProcess(
            windows::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
    }) else {
        return String::new();
    };
    let mut buf = [0u16; 260];
    let mut len = buf.len() as u32;
    // SAFETY: `proc_handle` is a live handle from OpenProcess and `buf` is writable for `len` u16s.
    let ok = unsafe {
        windows::Win32::System::Threading::QueryFullProcessImageNameW(
            proc_handle,
            windows::Win32::System::Threading::PROCESS_NAME_FORMAT(0),
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .is_ok();
    // SAFETY: closes the handle returned by OpenProcess above.
    let _ = unsafe { windows::Win32::Foundation::CloseHandle(proc_handle) };
    if !ok {
        return String::new();
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    full.rsplit(['\\', '/']).next().unwrap_or(&full).to_owned()
}

/// True for known Chromium/Electron process names whose UIA document tree may start lazy.
fn is_chromium_process_name(name: &str) -> bool {
    let stem = name
        .trim()
        .to_ascii_lowercase()
        .strip_suffix(".exe")
        .unwrap_or(&name.trim().to_ascii_lowercase())
        .to_owned();
    matches!(
        stem.as_str(),
        "chrome"
            | "msedge"
            | "code"
            | "electron"
            | "discord"
            | "slack"
            | "brave"
            | "vivaldi"
            | "opera"
            | "spotify"
            | "teams"
            | "ms-teams"
            | "obsidian"
            | "notion"
    )
}

fn is_chromium_window(hwnd: HWND) -> bool {
    hwnd_class_name(hwnd).starts_with("Chrome_WidgetWin_")
        || is_chromium_process_name(&window_process_name(hwnd))
}

/// True when a Chromium/Electron capture has no `Document` node or only empty `Document`s.
fn needs_chromium_wake(tree: &UiTree) -> bool {
    fn scan(node: &UiNode, saw_doc: &mut bool, saw_populated_doc: &mut bool) {
        if node.props.role == ControlRole::Document {
            *saw_doc = true;
            if !node.children.is_empty() || node.children_total > 0 {
                *saw_populated_doc = true;
                return;
            }
        }
        for c in &node.children {
            scan(c, saw_doc, saw_populated_doc);
            if *saw_populated_doc {
                return;
            }
        }
    }
    let (mut saw_doc, mut saw_populated_doc) = (false, false);
    scan(&tree.root, &mut saw_doc, &mut saw_populated_doc);
    !saw_doc || !saw_populated_doc
}

unsafe extern "system" fn collect_render_hosts(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points to a live `Vec<HWND>` for the duration of `EnumChildWindows`.
    let out = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    if out.len() < 8 && hwnd_class_name(hwnd).contains("RenderWidgetHost") {
        out.push(hwnd);
    }
    BOOL::from(true)
}

/// Wakes a background Chromium/Electron renderer's accessibility tree without focusing it.
fn wake_chromium_accessibility(hwnd: HWND) {
    let mut targets: Vec<HWND> = Vec::new();
    // SAFETY: `targets` outlives the synchronous `EnumChildWindows` call.
    let _ = unsafe {
        EnumChildWindows(
            Some(hwnd),
            Some(collect_render_hosts),
            LPARAM(&mut targets as *mut Vec<HWND> as isize),
        )
    };
    if targets.is_empty() {
        targets.push(hwnd);
    }
    for target in targets {
        let mut ignored: usize = 0;
        // SAFETY: sends WM_GETOBJECT with OBJID_CLIENT and a short timeout so hung apps abort.
        let _ = unsafe {
            SendMessageTimeoutW(
                target,
                WM_GETOBJECT,
                WPARAM(0),
                LPARAM(OBJID_CLIENT.0 as isize),
                SMTO_ABORTIFHUNG,
                250,
                Some(&mut ignored),
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use winwright_contracts::ErrorCode;

    use super::*;

    #[test]
    fn slots_are_epoch_qualified_and_never_reused() {
        let mut slots = Slots::new(7);
        let a = slots.store("a");
        let b = slots.store("b");
        assert_eq!(*slots.get(a).unwrap(), "a");
        slots.release(&[a]);
        assert_eq!(slots.get(a).unwrap_err().code(), ErrorCode::ElementStale);
        let c = slots.store("c");
        assert!(c.slot > b.slot, "released numbers are not handed out again");
        let foreign = ElementKey {
            worker_epoch: 6,
            slot: b.slot,
        };
        assert_eq!(
            slots.get(foreign).unwrap_err().code(),
            ErrorCode::ElementStale
        );
        slots.release(&[foreign]);
        assert_eq!(
            *slots.get(b).unwrap(),
            "b",
            "a stale epoch releases nothing"
        );
        slots.replace(b, "b2");
        assert_eq!(*slots.get(b).unwrap(), "b2");
    }

    #[test]
    fn a_failed_walk_releases_exactly_the_slots_it_stored() {
        let mut slots = Slots::new(1);
        let kept = slots.store("snapshot from an earlier walk");
        let mark = slots.mark();
        let partial: Vec<ElementKey> = (0..5).map(|_| slots.store("partial")).collect();
        slots.release_since(mark);
        assert_eq!(slots.len(), 1);
        assert!(slots.get(kept).is_ok());
        assert!(partial.iter().all(|k| slots.get(*k).is_err()));
        assert!(slots.store("next").slot > partial[4].slot);
    }

    #[test]
    fn partial_event_subscription_is_detached_and_never_duplicated() {
        let listeners = Arc::new(AtomicUsize::new(1));
        let complete = Arc::new(AtomicBool::new(false));
        let (tx, _rx) = tokio::sync::watch::channel(0);
        let mut events =
            EventState::new(Arc::new(tx), Arc::clone(&listeners), Arc::clone(&complete));
        let (subscribed, unsubscribed) = (Cell::new(0), Cell::new(0));
        let reconcile = |events: &mut EventState| {
            events.reconcile_with(
                |_| {
                    subscribed.set(subscribed.get() + 1);
                    false // e.g. the focus handler failed but window handlers registered
                },
                || unsubscribed.set(unsubscribed.get() + 1),
            );
        };
        reconcile(&mut events);
        reconcile(&mut events);
        assert_eq!(subscribed.get(), 1, "handlers are registered once per wait");
        assert!(
            !complete.load(Ordering::Acquire),
            "partial subscribe stays incomplete"
        );
        listeners.store(0, Ordering::Release);
        reconcile(&mut events);
        assert_eq!(unsubscribed.get(), 1, "what did register is removed");
        reconcile(&mut events);
        assert_eq!((subscribed.get(), unsubscribed.get()), (1, 1));
    }

    #[test]
    fn chromium_process_names_match_common_electron_and_browser_apps() {
        for name in [
            "chrome.exe",
            "MSEdge.EXE",
            "Code.exe",
            "electron",
            "Discord.exe",
            "Slack.exe",
            "notion.exe",
        ] {
            assert!(is_chromium_process_name(name), "{name}");
        }
        assert!(!is_chromium_process_name("notepad.exe"));
        assert!(!is_chromium_process_name("explorer.exe"));
    }

    #[test]
    fn chromium_wake_triggers_only_for_missing_or_empty_document() {
        let node = |role, children: Vec<UiNode>, total: u32| UiNode {
            key: ElementKey {
                worker_epoch: 1,
                slot: 1,
            },
            props: UiProps {
                role,
                ..Default::default()
            },
            children,
            children_total: total,
        };
        let chrome_only = UiTree {
            root: node(
                ControlRole::Window,
                vec![node(ControlRole::ToolBar, vec![], 0)],
                1,
            ),
            node_count: 2,
            truncated: false,
        };
        assert!(needs_chromium_wake(&chrome_only));

        let empty_doc = UiTree {
            root: node(
                ControlRole::Window,
                vec![node(ControlRole::Document, vec![], 0)],
                1,
            ),
            node_count: 2,
            truncated: false,
        };
        assert!(needs_chromium_wake(&empty_doc));

        let populated_doc = UiTree {
            root: node(
                ControlRole::Window,
                vec![node(
                    ControlRole::Document,
                    vec![node(ControlRole::Button, vec![], 0)],
                    1,
                )],
                1,
            ),
            node_count: 3,
            truncated: false,
        };
        assert!(!needs_chromium_wake(&populated_doc));
    }
}
