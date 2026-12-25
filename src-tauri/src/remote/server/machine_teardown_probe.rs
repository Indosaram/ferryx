use std::{collections::HashMap, sync::LazyLock};
use tokio::sync::oneshot;

struct Probe {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
    finished: oneshot::Sender<()>,
}
static PROBES: LazyLock<parking_lot::Mutex<HashMap<String, Probe>>> =
    LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

pub(crate) fn register(
    id: &str,
) -> (
    oneshot::Receiver<()>,
    oneshot::Sender<()>,
    oneshot::Receiver<()>,
) {
    let (entered, entry) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let (finished, completion) = oneshot::channel();
    assert!(PROBES
        .lock()
        .insert(
            id.into(),
            Probe {
                entered,
                release: resume,
                finished
            }
        )
        .is_none());
    (entry, release, completion)
}

pub(super) async fn before(id: &str) -> Option<oneshot::Sender<()>> {
    let probe = PROBES.lock().remove(id);
    let probe = probe?;
    let _ = probe.entered.send(());
    let _ = probe.release.await;
    Some(probe.finished)
}
