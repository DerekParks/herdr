//! Delay host sleep briefly so agent sessions can be checkpointed first
//! (fork feature). Holds a logind "sleep" delay inhibitor while awake; on
//! `PrepareForSleep(true)` runs the callback, waits for it within `budget`,
//! then releases the lock so the host can sleep. Retaken after resume.

use std::time::Duration;

use futures_util::StreamExt;

use crate::platform::{SleepHook, WakeHook};

pub(crate) fn monitor_host_sleep(
    on_sleep: SleepHook,
    on_wake: WakeHook,
    budget: Duration,
) -> Option<tokio::task::JoinHandle<()>> {
    Some(tokio::spawn(async move {
        let mut retry = Duration::from_secs(1);
        loop {
            let result = async {
                watch(
                    zbus::Connection::system().await?,
                    &on_sleep,
                    &on_wake,
                    budget,
                )
                .await
            }
            .await;
            match result {
                Ok(()) => retry = Duration::from_secs(1),
                Err(err) => tracing::debug!(err = %err, "host sleep hook unavailable"),
            }
            tokio::time::sleep(retry).await;
            retry = (retry * 2).min(Duration::from_secs(60));
        }
    }))
}

async fn take_lock(manager: &zbus::Proxy<'_>) -> zbus::Result<zbus::zvariant::OwnedFd> {
    manager
        .call(
            "Inhibit",
            &(
                "sleep",
                "Herdr",
                "Checkpoint agent sessions before sleep",
                "delay",
            ),
        )
        .await
}

async fn watch(
    connection: zbus::Connection,
    on_sleep: &SleepHook,
    on_wake: &WakeHook,
    budget: Duration,
) -> zbus::Result<()> {
    let manager = zbus::Proxy::new(
        &connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await?;
    let mut owners = manager.receive_owner_changed().await?;
    let mut signals = manager.receive_signal("PrepareForSleep").await?;
    let mut lock = Some(take_lock(&manager).await?);
    tracing::debug!("host sleep hook ready");
    loop {
        tokio::select! {
            _ = owners.next() => return Ok(()),
            signal = signals.next() => {
                let Some(signal) = signal else { return Ok(()) };
                let preparing: bool = signal.body().deserialize()?;
                if preparing {
                    if lock.is_some() {
                        let started = std::time::Instant::now();
                        let done = on_sleep(budget);
                        let finished = tokio::time::timeout(budget, done).await.is_ok();
                        tracing::info!(
                            finished,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "pre-sleep agent checkpoint"
                        );
                    }
                    lock = None;
                } else {
                    if lock.is_none() {
                        lock = Some(take_lock(&manager).await?);
                    }
                    on_wake();
                }
            }
        }
    }
}
