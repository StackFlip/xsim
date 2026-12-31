//! Metal events of one guest process, and the connection that hears when they reach a value.

use std::collections::BTreeMap;
use std::io;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use metal2vulkan_runtime::{CommandBuffer, SharedEvent};

use super::VulkanHost;
use crate::protocol::{MvhResp, send_resp};
use crate::wire::{u32_le, u64_le};

/// Serialized commands of a command buffer that belong to no encoder.
pub(crate) const WAIT_FOR_EVENT: u32 = 400;
pub(crate) const SIGNAL_EVENT: u32 = 401;

/// Notifications kept for a process whose connection is not there yet.
const MAX_WAITING: usize = 4096;
/// A reader that stops reading must not hold up the thread that completes GPU work.
const SEND_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Default)]
struct NotifierState {
    stream: Option<UnixStream>,
    waiting: Vec<(u32, u64)>,
}

/// Sends `(notification, value)` pairs as response frames, in the order the values were reached.
#[derive(Default)]
struct EventNotifier {
    state: Mutex<NotifierState>,
}

impl EventNotifier {
    fn notify(&self, notification: u32, value: u64) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match &state.stream {
            Some(stream) => {
                if send_notification(stream, notification, value).is_err() {
                    state.stream = None;
                }
            }
            None if state.waiting.len() < MAX_WAITING => state.waiting.push((notification, value)),
            None => {}
        }
    }

    fn connect(&self, stream: UnixStream) -> io::Result<()> {
        stream.set_write_timeout(Some(SEND_TIMEOUT))?;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        for (notification, value) in std::mem::take(&mut state.waiting) {
            send_notification(&stream, notification, value)?;
        }
        state.stream = Some(stream);
        Ok(())
    }

    /// End the connection, so that its reader on the other side stops too.
    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(stream) = state.stream.take() {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the other side may have closed the connection already"
            )]
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn send_notification(stream: &UnixStream, notification: u32, value: u64) -> io::Result<()> {
    send_resp(stream, &MvhResp::ok(u64::from(notification), value), &[])
}

/// An event for as long as a process or a handle has it. Work that still waits for it then goes on,
/// because nobody can signal it any more.
struct HeldEvent(SharedEvent);

impl Drop for HeldEvent {
    fn drop(&mut self) {
        self.0.set_signaled_value(u64::MAX);
    }
}

/// An event as one process knows it.
struct ProcessEvent {
    held: Arc<HeldEvent>,
    /// The highest value that this process let GPU work wait for.
    waited: AtomicU64,
    /// The highest value that this process set or read.
    known: AtomicU64,
}

impl ProcessEvent {
    fn new(held: Arc<HeldEvent>) -> Self {
        Self {
            held,
            waited: AtomicU64::new(0),
            known: AtomicU64::new(0),
        }
    }

    fn holds_work_back(&self) -> bool {
        self.waited.load(Ordering::Acquire) > self.held.0.signaled_value()
    }
}

/// The events a guest process created. `MTLEvent` and `MTLSharedEvent` arrive as the same request.
#[derive(Default)]
pub(crate) struct ProcessEvents {
    events: BTreeMap<u32, Arc<ProcessEvent>>,
    /// What `newSharedEventHandle` gave out, until the last holder of the handle is gone.
    handles: BTreeMap<u32, Arc<HeldEvent>>,
    /// Deleted events that somebody else has, and that work of this process still waits for.
    awaited: Vec<Weak<HeldEvent>>,
    notifier: Arc<EventNotifier>,
}

impl ProcessEvents {
    pub(crate) fn contains(&self, event_ref: u32) -> bool {
        self.events.contains_key(&event_ref) || self.handles.contains_key(&event_ref)
    }

    fn get(&self, event_ref: u32) -> Result<&Arc<ProcessEvent>, String> {
        self.events
            .get(&event_ref)
            .ok_or_else(|| format!("unknown event ref {event_ref}"))
    }

    /// Forget an event. Other processes and handles keep it.
    pub(crate) fn remove(&mut self, event_ref: u32) -> bool {
        self.events.remove(&event_ref).is_some_and(|event| {
            if event.holds_work_back() {
                self.awaited.push(Arc::downgrade(&event.held));
            }
            true
        })
    }

    /// The process is gone: let its GPU work finish and end the notifications.
    pub(crate) fn retire(&mut self) {
        self.notifier.close();
        self.handles.clear();
        for event in std::mem::take(&mut self.events).into_values() {
            if event.holds_work_back() {
                event.held.0.set_signaled_value(u64::MAX);
            }
        }
        for held in self.awaited.drain(..).filter_map(|held| held.upgrade()) {
            held.0.set_signaled_value(u64::MAX);
        }
    }

    /// Record one `encodeWaitForEvent` or `encodeSignalEvent` command.
    pub(crate) fn encode(&self, cb: &CommandBuffer, cmd_id: u32, pay: &[u8]) -> Result<(), String> {
        let known = self.get(u32_le(pay, 0)?)?;
        let event = known.held.0.as_event();
        let value = u64_le(pay, 4)?;
        match cmd_id {
            WAIT_FOR_EVENT => {
                known.waited.fetch_max(value, Ordering::AcqRel);
                cb.encode_wait_for_event(event, value)
            }
            SIGNAL_EVENT => cb.encode_signal_event(event, value),
            other => return Err(format!("unsupported event command {other}")),
        }
        .map_err(|e| format!("event command {cmd_id} failed: {e}"))
    }
}

impl VulkanHost {
    /// Create an event with the value 0.
    ///
    /// # Errors
    /// Returns an error for an unknown process or when Vulkan makes no semaphore.
    pub fn new_event(&self, process_ref: u64) -> Result<u32, String> {
        let handle = self.process(process_ref)?;
        let mut proc = handle.lock()?;
        let event = self
            .device
            .new_shared_event()
            .map_err(|e| format!("new_shared_event failed: {e}"))?;
        let ref_id = proc.alloc_ref()?;
        let event = ProcessEvent::new(Arc::new(HeldEvent(event)));
        proc.events.events.insert(ref_id, Arc::new(event));
        Ok(ref_id)
    }

    /// `signaledValue`, and whether it is news to this process: the GPU or another process raised it.
    ///
    /// # Errors
    /// Returns an error for an unknown process or event.
    pub fn event_value(&self, process_ref: u64, event_ref: u32) -> Result<(u64, bool), String> {
        let event = self.process_event(process_ref, event_ref)?;
        let value = event.held.0.signaled_value();
        let news = event.known.fetch_max(value, Ordering::AcqRel) < value;
        Ok((value, news))
    }

    /// `newSharedEventHandle`: a reference to the event that outlives the event object.
    ///
    /// # Errors
    /// Returns an error for an unknown process or event.
    pub fn new_event_handle(&self, process_ref: u64, event_ref: u32) -> Result<u32, String> {
        let handle = self.process(process_ref)?;
        let mut proc = handle.lock()?;
        let held = Arc::clone(&proc.events.get(event_ref)?.held);
        let handle_ref = proc.alloc_ref()?;
        proc.events.handles.insert(handle_ref, held);
        Ok(handle_ref)
    }

    /// Nobody has this handle any more. False when the process has no such handle.
    ///
    /// # Errors
    /// Returns an error for an unknown process.
    pub fn delete_event_handle(&self, process_ref: u64, handle_ref: u32) -> Result<bool, String> {
        let handle = self.process(process_ref)?;
        let removed = handle.lock()?.events.handles.remove(&handle_ref);
        Ok(removed.is_some())
    }

    /// `newSharedEventWithHandle:`: the same event for `process_ref`, from a handle of `owner_ref`.
    ///
    /// # Errors
    /// Returns an error for an unknown process or handle.
    pub fn new_event_with_handle(
        &self,
        process_ref: u64,
        owner_ref: u64,
        handle_ref: u32,
    ) -> Result<u32, String> {
        let owner = self.process(owner_ref)?;
        let held = owner.lock()?.events.handles.get(&handle_ref).cloned();
        let held = held.ok_or_else(|| format!("unknown event handle {handle_ref}"))?;
        let handle = self.process(process_ref)?;
        let mut proc = handle.lock()?;
        let ref_id = proc.alloc_ref()?;
        let event = Arc::new(ProcessEvent::new(held));
        proc.events.events.insert(ref_id, event);
        Ok(ref_id)
    }

    fn process_event(&self, process_ref: u64, event_ref: u32) -> Result<Arc<ProcessEvent>, String> {
        let handle = self.process(process_ref)?;
        let event = Arc::clone(handle.lock()?.events.get(event_ref)?);
        Ok(event)
    }

    /// `setSignaledValue:`.
    ///
    /// # Errors
    /// Returns an error for an unknown process or event.
    pub fn set_event_value(
        &self,
        process_ref: u64,
        event_ref: u32,
        value: u64,
    ) -> Result<(), String> {
        let event = self.process_event(process_ref, event_ref)?;
        event.known.fetch_max(value, Ordering::AcqRel);
        event.held.0.set_signaled_value(value);
        Ok(())
    }

    /// Report `notification` once the event reaches `value`, at once if it already has.
    ///
    /// # Errors
    /// Returns an error for an unknown process or event, or while the device shuts down.
    pub fn notify_event(
        &self,
        process_ref: u64,
        event_ref: u32,
        notification: u32,
        value: u64,
    ) -> Result<(), String> {
        let (event, notifier) = {
            let handle = self.process(process_ref)?;
            let proc = handle.lock()?;
            let notifier = Arc::clone(&proc.events.notifier);
            (Arc::clone(proc.events.get(event_ref)?), notifier)
        };
        event
            .held
            .0
            .notify_listener(value, move |reached| notifier.notify(notification, reached))
            .map_err(|e| format!("notify_listener failed: {e}"))
    }

    /// Send the notifications of a process over `stream` from now on.
    ///
    /// # Errors
    /// Returns an error for an unknown process or a broken connection.
    pub fn listen_events(&self, process_ref: u64, stream: &UnixStream) -> Result<(), String> {
        let notifier = Arc::clone(&self.process(process_ref)?.lock()?.events.notifier);
        stream
            .try_clone()
            .and_then(|stream| notifier.connect(stream))
            .map_err(|e| format!("event connection failed: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    use super::EventNotifier;
    use crate::protocol::{MvhResp, RESP_SIZE};

    fn read_one(stream: &mut UnixStream) -> MvhResp {
        let mut frame = [0u8; RESP_SIZE];
        stream.read_exact(&mut frame).unwrap();
        MvhResp::decode(&frame)
    }

    #[test]
    fn notifications_wait_for_the_connection_and_keep_their_order() {
        let notifier = EventNotifier::default();
        notifier.notify(1, 10);
        notifier.notify(2, 20);
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        notifier.connect(ours).unwrap();
        notifier.notify(3, 30);

        for (notification, value) in [(1, 10), (2, 20), (3, 30)] {
            let resp = read_one(&mut theirs);
            assert_eq!((resp.value0, resp.value1), (notification, value));
        }
    }

    #[test]
    fn a_closed_connection_ends_the_reader_and_later_notifications_do_no_harm() {
        let notifier = EventNotifier::default();
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        notifier.connect(ours).unwrap();
        notifier.close();
        assert_eq!(theirs.read(&mut [0u8; RESP_SIZE]).unwrap(), 0);
        notifier.notify(1, 1);

        let (ours, theirs) = UnixStream::pair().unwrap();
        notifier.connect(ours).unwrap();
        drop(theirs);
        notifier.notify(2, 2);
        assert!(notifier.state.lock().unwrap().stream.is_none());
    }
}
