//! Delay host sleep briefly so agent sessions can be checkpointed first
//! (fork feature). macOS waits for every `kIOMessageSystemWillSleep`
//! receiver to answer with `IOAllowPowerChange` (up to about 30 seconds);
//! the answer is sent once the callback finishes or `budget` runs out.
//! Idle-sleep requests (`kIOMessageCanSystemSleep`) are allowed at once: the
//! checkpoint runs at WillSleep, which follows every granted sleep.

use std::ffi::{c_char, c_void};
use std::io;
use std::time::Duration;

use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::platform::{SleepHook, WakeHook};

const CAN_SLEEP: u32 = 0xe0000270;
const WILL_SLEEP: u32 = 0xe0000280;
const HAS_POWERED_ON: u32 = 0xe0000300;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IORegisterForSystemPower(
        context: *mut c_void,
        port: *mut *mut c_void,
        callback: unsafe extern "C" fn(*mut c_void, u32, u32, *mut c_void),
        notifier: *mut u32,
    ) -> u32;
    fn IODeregisterForSystemPower(notifier: *mut u32) -> i32;
    fn IONotificationPortSetDispatchQueue(port: *mut c_void, queue: *mut c_void);
    fn IONotificationPortDestroy(port: *mut c_void);
    fn IOServiceClose(connection: u32) -> i32;
    fn IOAllowPowerChange(connection: u32, notification: isize) -> i32;
}

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attributes: *const c_void) -> *mut c_void;
    fn dispatch_sync_f(
        queue: *mut c_void,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
    fn dispatch_release(object: *mut c_void);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PowerMessage {
    /// The host is about to sleep; answer with this notification id.
    WillSleep(isize),
    Woke,
}

pub(crate) fn monitor_host_sleep(
    on_sleep: SleepHook,
    on_wake: WakeHook,
    budget: Duration,
) -> Option<tokio::task::JoinHandle<()>> {
    let (sender, receiver) = unbounded_channel();
    let registration = match Registration::new(sender) {
        Ok(registration) => registration,
        Err(error) => {
            tracing::debug!(%error, "host sleep hook unavailable");
            return None;
        }
    };
    tracing::debug!("host sleep hook ready");
    Some(tokio::spawn(run(
        registration,
        receiver,
        on_sleep,
        on_wake,
        budget,
    )))
}

async fn run(
    registration: Registration,
    mut receiver: UnboundedReceiver<PowerMessage>,
    on_sleep: SleepHook,
    on_wake: WakeHook,
    budget: Duration,
) {
    while let Some(message) = receiver.recv().await {
        match message {
            PowerMessage::WillSleep(notification) => {
                // Answers the notification even if this task is aborted mid-checkpoint.
                let allow = AllowOnDrop {
                    connection: registration.context.connection,
                    notification,
                };
                let started = std::time::Instant::now();
                let finished = tokio::time::timeout(budget, on_sleep(budget)).await.is_ok();
                tracing::info!(
                    finished,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "pre-sleep agent checkpoint"
                );
                drop(allow);
            }
            PowerMessage::Woke => on_wake(),
        }
    }
}

struct AllowOnDrop {
    connection: u32,
    notification: isize,
}

impl Drop for AllowOnDrop {
    fn drop(&mut self) {
        unsafe { IOAllowPowerChange(self.connection, self.notification) };
    }
}

struct Context {
    sender: UnboundedSender<PowerMessage>,
    connection: u32,
}

struct Registration {
    context: Box<Context>,
    port: *mut c_void,
    notifier: u32,
    queue: *mut c_void,
}

// IOKit handles and dispatch queues support teardown from another thread.
unsafe impl Send for Registration {}

impl Registration {
    fn new(sender: UnboundedSender<PowerMessage>) -> io::Result<Self> {
        let mut registration = Self {
            context: Box::new(Context {
                sender,
                connection: 0,
            }),
            port: std::ptr::null_mut(),
            notifier: 0,
            queue: std::ptr::null_mut(),
        };
        // No callback is delivered until the notification port is scheduled below.
        registration.context.connection = unsafe {
            IORegisterForSystemPower(
                std::ptr::from_mut(registration.context.as_mut()).cast(),
                &mut registration.port,
                notify,
                &mut registration.notifier,
            )
        };
        if registration.context.connection == 0 {
            return Err(io::Error::other("IORegisterForSystemPower failed"));
        }
        registration.queue =
            unsafe { dispatch_queue_create(c"herdr.host-sleep".as_ptr(), std::ptr::null()) };
        if registration.queue.is_null() {
            return Err(io::Error::other("dispatch_queue_create failed"));
        }
        unsafe { IONotificationPortSetDispatchQueue(registration.port, registration.queue) };
        Ok(registration)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // Stop native deliveries, then drain callbacks before releasing their context.
        unsafe {
            if self.notifier != 0 {
                IODeregisterForSystemPower(&mut self.notifier);
            }
            if !self.port.is_null() {
                IONotificationPortSetDispatchQueue(self.port, std::ptr::null_mut());
                IONotificationPortDestroy(self.port);
            }
            if !self.queue.is_null() {
                dispatch_sync_f(self.queue, std::ptr::null_mut(), drained);
                dispatch_release(self.queue);
            }
            if self.context.connection != 0 {
                IOServiceClose(self.context.connection);
            }
        }
    }
}

unsafe extern "C" fn drained(_context: *mut c_void) {}

unsafe extern "C" fn notify(
    context: *mut c_void,
    _service: u32,
    message: u32,
    argument: *mut c_void,
) {
    // The boxed context outlives this serial dispatch queue's callbacks.
    let context = unsafe { &*context.cast::<Context>() };
    let message = match message {
        CAN_SLEEP => {
            unsafe { IOAllowPowerChange(context.connection, argument as isize) };
            return;
        }
        WILL_SLEEP => PowerMessage::WillSleep(argument as isize),
        HAS_POWERED_ON => PowerMessage::Woke,
        _ => return,
    };
    if let Err(error) = context.sender.send(message) {
        // Nobody will answer: never hold up sleep.
        if let PowerMessage::WillSleep(notification) = error.0 {
            unsafe { IOAllowPowerChange(context.connection, notification) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn will_sleep_and_wake_are_forwarded_with_the_notification_id() {
        let (sender, mut receiver) = unbounded_channel();
        let mut registration = Registration::new(sender).unwrap();
        let context = std::ptr::from_mut(registration.context.as_mut()).cast();
        unsafe {
            notify(context, 0, WILL_SLEEP, 42 as *mut c_void);
            notify(context, 0, HAS_POWERED_ON, std::ptr::null_mut());
        }
        assert_eq!(receiver.try_recv().unwrap(), PowerMessage::WillSleep(42));
        assert_eq!(receiver.try_recv().unwrap(), PowerMessage::Woke);
        drop(registration);
        assert!(receiver.is_closed());
    }
}
