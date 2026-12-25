//! The handles an agent names elements by, and when each is forgotten.
//!
//! `waldod` runs from one login to the next, and every page a browser shows
//! brings hundreds of elements, so a handle is kept only while something can
//! still use it. That is never judged by age or by number, nor by an element
//! missing from a later snapshot, which leaves elements out. A handle goes
//! once its application has left the accessibility bus, or says the element
//! is gone.

use std::collections::{BTreeMap, BTreeSet};

use atspi_common::State;
use waldo_protocol::{
    AccessibilityNode, AccessibilityOperation, ElementHandle, ErrorCode, ProtocolError, WindowId,
};

use crate::{
    ACCESSIBLE, BusSource, ObjectKey, ObservedElement, ReadError, proxy, read_states, required,
    stale_target,
};

/// How many elements a snapshot asks after for each handle issued since the
/// one before. More than one, so that the asking gains on the issuing: the
/// handles kept level off near twice those whose elements still exist.
const ASKED_PER_ISSUED: u64 = 2;
/// How many more elements every snapshot asks after, which clears what is
/// left once no more handles are issued.
const ASKED_REGARDLESS: u64 = 16;

/// What the registry asks of the desktop to learn which handles nothing can
/// use any longer.
pub(crate) trait ElementOwners {
    /// The names of the connections on the accessibility bus.
    fn connections(&self) -> Result<BTreeSet<String>, ReadError>;
    /// Whether the application still has the object at `key`.
    fn exists(&self, key: &ObjectKey) -> Result<bool, ReadError>;
}

impl ElementOwners for BusSource<'_> {
    fn connections(&self) -> Result<BTreeSet<String>, ReadError> {
        let daemon = self.bus.object(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
        )?;
        let names: Vec<String> = required(
            &daemon,
            daemon.call("ListNames", &()),
            "list the connections on the accessibility bus",
        )?;
        Ok(names.into_iter().collect())
    }

    fn exists(&self, key: &ObjectKey) -> Result<bool, ReadError> {
        let accessible = proxy(&self.bus, key, ACCESSIBLE)?;
        match read_states(&accessible) {
            // An application that still answers for an object it has done
            // away with marks it so.
            Ok(states) => Ok(!states.contains(State::Defunct)),
            Err(ReadError::Gone) => Ok(false),
            Err(error) => Err(error),
        }
    }
}

/// The opaque handles issued for AT-SPI objects, each meaning the object
/// and identity it was issued for.
pub(crate) struct HandleRegistry {
    next_handle: u64,
    pub(crate) handles: BTreeMap<ElementHandle, ObservedElement>,
    reverse_handles: BTreeMap<ObjectKey, ElementHandle>,
    /// How many snapshots have been taken.
    snapshots: u64,
    /// The next handle there was to issue at the end of the last snapshot.
    issued_before: u64,
}

impl HandleRegistry {
    pub(crate) fn new() -> Self {
        Self {
            next_handle: 1,
            handles: BTreeMap::new(),
            reverse_handles: BTreeMap::new(),
            snapshots: 0,
            issued_before: 1,
        }
    }

    /// The element an action names, where its handle was issued for an
    /// element of one of `windows`: those the observation the action's batch
    /// cites grounds `operation` in. An element of any other window is
    /// refused, so an action never lands in a window other than the one the
    /// agent planned it from.
    pub(crate) fn observed_for_action(
        &self,
        element: &ElementHandle,
        windows: &[&WindowId],
        operation: &AccessibilityOperation,
    ) -> Result<ObservedElement, ProtocolError> {
        let observed = self
            .handles
            .get(element)
            .ok_or_else(|| stale_target("accessibility handle is unknown"))?;
        if !windows.contains(&&observed.window) {
            let window = &observed.window.0;
            let message = if matches!(operation, AccessibilityOperation::Focus {}) {
                format!(
                    "the element is in window {window}, which did not have focus in the cited observation, and the focus operation acts only in the window that has it; nothing was sent. To set the element's text, value or selection, or to invoke it, no focus is needed: observe with accessibility_window naming that window. Where the element itself must have focus, focus that window with a window action, observe again with include_accessibility true, and use the handle that observation gives"
                )
            } else {
                format!(
                    "the element is in window {window}, which the cited observation neither had focused nor named in accessibility_window; nothing was sent. Without focusing that window, observe again with include_accessibility true and accessibility_window naming it, and use the handle that observation gives"
                )
            };
            return Err(ProtocolError {
                code: ErrorCode::StaleAccessibilityTarget,
                message,
                retryable: false,
            });
        }
        Ok(observed.clone())
    }

    /// The handle of the element at `key`, just read in the window at
    /// `window_root`: the one it has, or a new one.
    pub(crate) fn handle_for(
        &mut self,
        key: ObjectKey,
        window_root: ObjectKey,
        window: &WindowId,
        accessible_id: Option<String>,
    ) -> ElementHandle {
        if let Some(handle) = self.reverse_handles.get(&key).cloned() {
            let observed = self
                .handles
                .get_mut(&handle)
                .expect("every reverse handle names an issued handle");
            let same_identity = match (&observed.accessible_id, &accessible_id) {
                (Some(previous), Some(current)) => previous == current,
                _ => true,
            };
            if same_identity && observed.window_root == window_root && observed.window == *window {
                observed.last_asked = self.snapshots;
                if accessible_id.is_some() {
                    observed.accessible_id = accessible_id;
                }
                return handle;
            }
            // The object path now names a different control. The old handle
            // keeps meaning the old control, so it is retired rather than
            // silently redirected.
            self.forget(&handle);
        }
        let handle = ElementHandle(format!("element-{}", self.next_handle));
        self.next_handle = self
            .next_handle
            .checked_add(1)
            .expect("accessibility handle space exhausted");
        self.handles.insert(
            handle.clone(),
            ObservedElement {
                key: key.clone(),
                window_root,
                window: window.clone(),
                accessible_id,
                showed_value: false,
                last_asked: self.snapshots,
            },
        );
        self.reverse_handles.insert(key, handle.clone());
        handle
    }

    /// Moves `element`, issued for `observed`, to the object that carries its
    /// identity now.
    pub(crate) fn follow_identity(
        &mut self,
        element: &ElementHandle,
        observed: &ObservedElement,
        object: ObjectKey,
    ) -> Result<(), ProtocolError> {
        let Some(current) = self.handles.get_mut(element) else {
            return Err(stale_target(
                "accessibility handle was retired during refresh",
            ));
        };
        if current.key != observed.key || current.accessible_id != observed.accessible_id {
            return Err(stale_target("accessibility handle changed during refresh"));
        }
        let previous = std::mem::replace(&mut current.key, object.clone());
        self.release_object(&previous, element);
        self.reverse_handles.insert(object, element.clone());
        Ok(())
    }

    /// Forgets handles nothing can use any longer, after a snapshot that
    /// listed `listed`: every one whose application has left the bus, and
    /// those whose application says, when asked, that the element is gone.
    ///
    /// Only the applications the snapshot was read from are asked, since they
    /// have just answered and another may not. Each snapshot asks after a
    /// number of elements in step with the handles issued since the last,
    /// those longest unasked first, so that they are all asked after in time
    /// and no snapshot waits on all of them. What cannot be learnt now is left
    /// for a later snapshot, so nothing here fails the one just taken.
    pub(crate) fn forget_gone(&mut self, owners: &dyn ElementOwners, listed: &[AccessibilityNode]) {
        let mut answering = BTreeSet::new();
        let mut windows = BTreeSet::new();
        for node in listed {
            if let Some(element) = self.handles.get_mut(&node.handle) {
                element.showed_value |= node.value.is_some();
                answering.insert(element.key.name.clone());
                answering.insert(element.window_root.name.clone());
                windows.insert(element.window_root.clone());
            }
        }
        if let Ok(connected) = owners.connections() {
            self.forget_departed(&connected);
        }

        let issued = self.next_handle - self.issued_before;
        self.issued_before = self.next_handle;
        let limit = issued
            .saturating_mul(ASKED_PER_ISSUED)
            .saturating_add(ASKED_REGARDLESS);
        let mut unasked: Vec<_> = self
            .handles
            .iter()
            .filter(|(_, element)| {
                element.last_asked < self.snapshots
                    && answering.contains(&element.key.name)
                    && answering.contains(&element.window_root.name)
            })
            .map(|(handle, element)| (element.last_asked, handle.clone()))
            .collect();
        unasked.sort();
        unasked.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        for (_, handle) in unasked {
            let Some(element) = self.handles.get_mut(&handle) else {
                continue;
            };
            element.last_asked = self.snapshots;
            match unusable(owners, element, &windows) {
                Ok(true) => self.forget(&handle),
                Ok(false) => {}
                // The application answered, but not with what was asked.
                Err(ReadError::Failed(error)) if error.code != ErrorCode::Cancelled => {}
                // Any more it was asked would end the same way.
                Err(_) => break,
            }
        }
        self.snapshots += 1;
    }

    /// Forgets the handles whose applications are not among `connected`. The
    /// bus gives a unique name, which starts with a colon, to one connection
    /// only and never again, so what it named cannot come back.
    fn forget_departed(&mut self, connected: &BTreeSet<String>) {
        let left = |key: &ObjectKey| key.name.starts_with(':') && !connected.contains(&key.name);
        let departed: Vec<_> = self
            .handles
            .iter()
            .filter(|(_, element)| {
                left(&element.key) && (!element.is_found_again() || left(&element.window_root))
            })
            .map(|(handle, _)| handle.clone())
            .collect();
        for handle in departed {
            self.forget(&handle);
        }
    }

    fn forget(&mut self, handle: &ElementHandle) {
        if let Some(element) = self.handles.remove(handle) {
            self.release_object(&element.key, handle);
        }
    }

    /// Leaves the object at `key` without a handle, where `handle` was the
    /// one it had: an object that a handle has followed its identity to may
    /// have been another handle's.
    fn release_object(&mut self, key: &ObjectKey, handle: &ElementHandle) {
        if self.reverse_handles.get(key) == Some(handle) {
            self.reverse_handles.remove(key);
        }
    }
}

impl ObservedElement {
    /// Whether a `set_value` would look for the element by its identity in
    /// its window, and so reach one the application has made anew since.
    fn is_found_again(&self) -> bool {
        self.showed_value && self.accessible_id.is_some()
    }
}

/// Whether nothing can be done by the handle of `element` any longer.
/// `windows` are the roots of windows known to exist.
fn unusable(
    owners: &dyn ElementOwners,
    element: &ObservedElement,
    windows: &BTreeSet<ObjectKey>,
) -> Result<bool, ReadError> {
    if owners.exists(&element.key)? {
        return Ok(false);
    }
    if !element.is_found_again() {
        return Ok(true);
    }
    Ok(!windows.contains(&element.window_root) && !owners.exists(&element.window_root)?)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use waldo_protocol::{LogicalPoint, LogicalRect};

    use super::*;
    use crate::{
        AccessibilityBackend, bus,
        scripted::{Answer, ScriptedBus},
    };

    /// The applications on a desktop, as the registry asks after them.
    #[derive(Default)]
    struct Desktop {
        connections: BTreeSet<String>,
        objects: BTreeSet<ObjectKey>,
        /// The names of applications that no longer answer.
        hung: BTreeSet<String>,
        /// Every object asked after, in order.
        asked: RefCell<Vec<ObjectKey>>,
    }

    impl ElementOwners for Desktop {
        fn connections(&self) -> Result<BTreeSet<String>, ReadError> {
            Ok(self.connections.clone())
        }

        fn exists(&self, key: &ObjectKey) -> Result<bool, ReadError> {
            self.asked.borrow_mut().push(key.clone());
            if self.hung.contains(&key.name) {
                return Err(ReadError::Unanswered(bus::unanswered("ask after it")));
            }
            Ok(self.objects.contains(key))
        }
    }

    impl Desktop {
        fn open(&mut self, objects: &[ObjectKey]) {
            for object in objects {
                self.connections.insert(object.name.clone());
                self.objects.insert(object.clone());
            }
        }

        fn close(&mut self, objects: &[ObjectKey]) {
            for object in objects {
                self.objects.remove(object);
            }
        }
    }

    fn object(name: &str, path: &str) -> ObjectKey {
        ObjectKey {
            name: name.into(),
            path: path.into(),
        }
    }

    /// `count` elements of the application on `name`.
    fn elements(name: &str, page: &str, count: usize) -> Vec<ObjectKey> {
        (0..count)
            .map(|index| object(name, &format!("/{page}/{index}")))
            .collect()
    }

    /// An element as a snapshot finds it, with an identity and a value where
    /// it has them.
    struct Read<'a> {
        object: &'a ObjectKey,
        identity: Option<&'a str>,
        value: Option<&'a str>,
    }

    fn plain(object: &ObjectKey) -> Read<'_> {
        Read {
            object,
            identity: None,
            value: None,
        }
    }

    /// Takes a snapshot of the window at `root` that lists `read` below it,
    /// and gives the handles of those, in order.
    fn snapshot(
        registry: &mut HandleRegistry,
        desktop: &Desktop,
        root: &ObjectKey,
        read: &[Read<'_>],
    ) -> Vec<ElementHandle> {
        let window = WindowId(root.path.clone());
        let listed: Vec<_> = std::iter::once(&plain(root))
            .chain(read)
            .map(|read| AccessibilityNode {
                handle: registry.handle_for(
                    read.object.clone(),
                    root.clone(),
                    &window,
                    read.identity.map(str::to_owned),
                ),
                application: "application".into(),
                window_id: Some(window.clone()),
                role: "element".into(),
                name: None,
                value: read.value.map(str::to_owned),
                text: None,
                states: Vec::new(),
                bounds: None,
                actions: Vec::new(),
                children: Vec::new(),
            })
            .collect();
        registry.forget_gone(desktop, &listed);
        listed.into_iter().skip(1).map(|node| node.handle).collect()
    }

    fn plain_snapshot(
        registry: &mut HandleRegistry,
        desktop: &Desktop,
        root: &ObjectKey,
        objects: &[ObjectKey],
    ) -> Vec<ElementHandle> {
        let read: Vec<_> = objects.iter().map(plain).collect();
        snapshot(registry, desktop, root, &read)
    }

    #[test]
    fn pages_left_one_after_another_leave_no_handles_behind() {
        let mut registry = HandleRegistry::new();
        let mut desktop = Desktop::default();
        let root = object(":1.7", "/window");
        desktop.open(std::slice::from_ref(&root));
        let mut left: Option<(Vec<ObjectKey>, ElementHandle)> = None;
        for visit in 0..50 {
            let page = elements(":1.7", &format!("page{visit}"), 200);
            desktop.open(&page);
            if let Some((left, _)) = &left {
                desktop.close(left);
            }
            let handles = plain_snapshot(&mut registry, &desktop, &root, &page);
            // The page's own elements and its window's.
            assert_eq!(registry.handles.len(), 201, "after visit {visit}");
            assert_eq!(registry.reverse_handles.len(), 201);
            if let Some((_, gone)) = left {
                let refused = registry
                    .observed_for_action(
                        &gone,
                        &[&WindowId(root.path.clone())],
                        &AccessibilityOperation::Select {},
                    )
                    .unwrap_err();
                assert_eq!(refused.code, ErrorCode::StaleAccessibilityTarget);
            }
            left = Some((page, handles[0].clone()));
        }
    }

    /// Elements a snapshot leaves out, such as a background tab's, are asked
    /// after among the rest, and keep their handles however long they go
    /// unlisted. They slow the forgetting of others and do not end it.
    #[test]
    fn elements_that_still_exist_keep_their_handles_and_the_rest_level_off() {
        let mut registry = HandleRegistry::new();
        let mut desktop = Desktop::default();
        let (tab, root) = (object(":1.7", "/tab"), object(":1.7", "/window"));
        desktop.open(&[tab.clone(), root.clone()]);
        let background = elements(":1.7", "background", 1000);
        desktop.open(&background);
        let kept = plain_snapshot(&mut registry, &desktop, &tab, &background);

        for visit in 0..200 {
            let page = elements(":1.7", &format!("page{visit}"), 50);
            desktop.open(&page);
            plain_snapshot(&mut registry, &desktop, &root, &page);
            desktop.close(&page);
            // Without forgetting there would be 11,000 by the end.
            assert!(
                registry.handles.len() < 2_500,
                "{} after visit {visit}",
                registry.handles.len()
            );
        }
        assert!(
            kept.iter()
                .all(|handle| registry.handles.contains_key(handle))
        );

        // With no more handles issued, what is left goes too.
        for _ in 0..200 {
            plain_snapshot(&mut registry, &desktop, &root, &[]);
        }
        // Those of the tab, and the two windows' own.
        assert_eq!(registry.handles.len(), 1_002);
    }

    #[test]
    fn an_application_that_left_the_bus_takes_its_handles_with_it() {
        let mut registry = HandleRegistry::new();
        let mut desktop = Desktop::default();
        let editor = object(":1.8", "/window");
        let field = object(":1.8", "/field");
        let slider = object(":1.8", "/slider");
        // A name that any connection may come to own.
        let service = object("org.example.Service", "/window");
        let other = object(":1.7", "/window");
        desktop.open(&[
            editor.clone(),
            field.clone(),
            slider.clone(),
            service.clone(),
            other.clone(),
        ]);
        let volume = Read {
            object: &slider,
            identity: Some("volume"),
            value: Some("3"),
        };
        snapshot(&mut registry, &desktop, &editor, &[plain(&field), volume]);
        plain_snapshot(&mut registry, &desktop, &service, &[]);
        assert_eq!(registry.handles.len(), 4);

        desktop.connections.remove(":1.8");
        desktop.connections.remove("org.example.Service");
        desktop.asked.borrow_mut().clear();
        plain_snapshot(&mut registry, &desktop, &other, &[]);

        let left: Vec<_> = registry
            .handles
            .values()
            .map(|element| element.key.clone())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(left.contains(&other) && left.contains(&service), "{left:?}");
        // The bus told, so no application was asked.
        assert!(desktop.asked.borrow().is_empty());
    }

    /// `set_value` finds an element the application has made anew by its
    /// identity in its window, so its handle outlives the object it was
    /// issued for, and goes with the window.
    #[test]
    fn a_handle_that_can_find_its_element_again_is_kept_while_its_window_is_open() {
        let mut registry = HandleRegistry::new();
        let mut desktop = Desktop::default();
        let (root, other) = (object(":1.7", "/window"), object(":1.7", "/other"));
        let slider = object(":1.7", "/slider");
        let button = object(":1.7", "/button");
        desktop.open(&[root.clone(), other.clone(), slider.clone(), button.clone()]);
        let handles = snapshot(
            &mut registry,
            &desktop,
            &root,
            &[
                Read {
                    object: &slider,
                    identity: Some("volume"),
                    value: Some("3"),
                },
                Read {
                    object: &button,
                    identity: Some("save"),
                    value: None,
                },
            ],
        );
        let [volume, save] = handles.as_slice() else {
            panic!("two elements were listed: {handles:?}");
        };

        desktop.close(&[slider, button]);
        for beside in [&root, &other] {
            plain_snapshot(&mut registry, &desktop, beside, &[]);
            assert!(registry.handles.contains_key(volume));
            assert!(!registry.handles.contains_key(save));
        }

        desktop.close(std::slice::from_ref(&root));
        plain_snapshot(&mut registry, &desktop, &other, &[]);
        assert!(!registry.handles.contains_key(volume));
        assert_eq!(registry.handles.len(), 1);
    }

    #[test]
    fn an_application_that_does_not_answer_is_not_waited_for_again_and_again() {
        let mut registry = HandleRegistry::new();
        let mut desktop = Desktop::default();
        let hung = elements(":1.8", "hung", 5);
        let other = object(":1.7", "/window");
        let others = elements(":1.7", "gone", 5);
        desktop.open(&hung);
        desktop.open(&others);
        desktop.open(std::slice::from_ref(&other));
        plain_snapshot(&mut registry, &desktop, &hung[0], &hung[1..]);
        plain_snapshot(&mut registry, &desktop, &other, &others);

        // It is not asked at all by a snapshot of another application's window.
        desktop.hung.insert(":1.8".into());
        desktop.asked.borrow_mut().clear();
        plain_snapshot(&mut registry, &desktop, &other, &[]);
        assert_eq!(desktop.asked.borrow().len(), others.len());
        assert!(desktop.asked.borrow().iter().all(|key| key.name == ":1.7"));

        // One that stops answering straight after its own snapshot is asked
        // once, and what it did not say is not taken for the element's end.
        desktop.asked.borrow_mut().clear();
        plain_snapshot(&mut registry, &desktop, &hung[0], &[]);
        assert_eq!(desktop.asked.borrow().len(), 1);
        assert_eq!(registry.handles.len(), hung.len() + others.len() + 1);
    }

    #[test]
    fn an_object_two_handles_have_meant_keeps_the_one_it_has_now() {
        let mut registry = HandleRegistry::new();
        let root = object(":1.7", "/window");
        let window = WindowId("7".into());
        let (old, new) = (object(":1.7", "/old"), object(":1.7", "/new"));
        let mut issue = |key: &ObjectKey| {
            registry.handle_for(key.clone(), root.clone(), &window, Some("volume".into()))
        };
        let (first, second) = (issue(&old), issue(&new));

        let observed = registry.handles[&first].clone();
        registry
            .follow_identity(&first, &observed, new.clone())
            .unwrap();
        registry.forget(&second);

        assert_eq!(registry.reverse_handles.get(&new), Some(&first));
        assert!(!registry.reverse_handles.contains_key(&old));
        assert_eq!(
            registry.handle_for(new, root, &window, Some("volume".into())),
            first
        );
    }

    #[test]
    fn taking_a_snapshot_forgets_what_the_bus_no_longer_has() {
        let bus = ScriptedBus::start("text", (0, 0), |_, _| Answer::AsUsual);
        let backend = AccessibilityBackend::initialise(&bus.endpoints()).unwrap();
        let departed = object(":1.77", "/window");
        let gone = backend.state.lock().unwrap().registry.handle_for(
            departed.clone(),
            departed,
            &WindowId("6".into()),
            None,
        );
        let window = bus.window("7");
        let screen = LogicalRect {
            origin: LogicalPoint { x: 0.0, y: 0.0 },
            width: 1920.0,
            height: 1080.0,
        };

        let snapshot = backend
            .snapshot(&window, std::slice::from_ref(&window), screen, None)
            .unwrap();

        assert_eq!(snapshot.nodes.len(), 2);
        let state = backend.state.lock().unwrap();
        assert!(!state.registry.handles.contains_key(&gone));
        for node in &snapshot.nodes {
            assert!(state.registry.handles.contains_key(&node.handle));
        }
    }
}
