mod window;

use crate::{
    actions::OpenFiefTrash, developer_caches::format_bytes, preferences::SettingsGlobal, root::Root,
};
use fief_external::fief_trash::{StoreLocation, TrashEntry, TrashStores};
use fief_model::fief_trash::{
    DeletionCandidate, FiefTrashSettings, auto_delete_held, select_for_disk,
};
use gpui::{App, AppContext, Context, Entity, Global, Priority, WindowHandle};
use std::{
    collections::{HashMap, HashSet},
    io,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Instant, SystemTime},
};

struct TrashApp {
    state: Entity<TrashState>,
    window: Option<WindowHandle<window::TrashView>>,
    opening: bool,
}

impl Global for TrashApp {}

struct TrashState {
    stores: TrashStores,
    main: WindowHandle<Root>,
    disks: HashMap<StoreLocation, Disk>,
    registry_error: Option<String>,
    reading_registry: bool,
    launched: Instant,
    changed: Option<Instant>,
    cancellation: Arc<AtomicU64>,
    status: Option<Status>,
}

#[derive(Default)]
struct Disk {
    snapshot: Arc<DiskSnapshot>,
    busy: bool,
    manual_running: bool,
    manual: Vec<(TrashEntry, ManualAction)>,
}

impl Disk {
    fn working(&self) -> bool {
        self.manual_running || !self.manual.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct DiskSnapshot {
    entries: Vec<MeasuredEntry>,
    store_unavailable: bool,
    errors: Vec<String>,
    automatic_errors: Vec<(String, String)>,
    manual_errors: Vec<String>,
}

impl DiskSnapshot {
    fn visible_entries(&self) -> &[MeasuredEntry] {
        if self.store_unavailable {
            &[]
        } else {
            &self.entries
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MeasuredEntry {
    entry: TrashEntry,
    size: Option<u64>,
    size_error: Option<String>,
}

#[derive(Clone, Copy)]
enum ManualAction {
    Restore,
    Delete,
}

#[derive(PartialEq, Eq)]
pub(super) struct Status {
    pub(super) label: String,
    pub(super) tooltip: String,
}

pub(super) fn initialize(main: WindowHandle<Root>, stores: TrashStores, cx: &mut App) {
    let launched = cx.background_executor().now();
    let state = cx.new(|_| TrashState {
        stores,
        main,
        disks: HashMap::new(),
        registry_error: None,
        reading_registry: false,
        launched,
        changed: None,
        cancellation: Arc::new(AtomicU64::new(0)),
        status: None,
    });
    cx.set_global(TrashApp {
        state,
        window: None,
        opening: false,
    });
    cx.on_action(|_: &OpenFiefTrash, cx| window::open(cx));
    let _ = main.update(cx, |root, _, cx| root.start_disk_trash_refresh(cx));
    refresh(cx);
}

pub(super) fn status(cx: &App) -> Option<&Status> {
    cx.try_global::<TrashApp>()?.state.read(cx).status.as_ref()
}

pub(super) fn settings_changed(cx: &mut App) {
    let Some(app) = cx.try_global::<TrashApp>() else {
        return;
    };
    let now = cx.background_executor().now();
    app.state.clone().update(cx, |state, _| {
        state.changed = Some(now);
        state.cancel_automatic();
    });
}

pub(super) fn refresh(cx: &mut App) {
    let Some(app) = cx.try_global::<TrashApp>() else {
        return;
    };
    app.state.clone().update(cx, |state, cx| {
        if state.reading_registry {
            return;
        }
        state.reading_registry = true;
        let stores = state.stores.clone();
        let work = cx
            .background_executor()
            .spawn_with_priority(Priority::Low, async move { stores.locations() });
        cx.spawn(async move |state, cx| {
            let locations = work.await;
            let _ = state.update(cx, |state, cx| {
                state.reading_registry = false;
                let before = state.registry_error.take();
                match locations {
                    Ok(locations) => {
                        let available: HashSet<_> = locations.into_iter().collect();
                        let previous = state.disks.len();
                        state.disks.retain(|store, _| available.contains(store));
                        if state.disks.len() != previous {
                            state.publish(cx);
                        }
                        for store in available {
                            state.start_disk(store, cx);
                        }
                    }
                    Err(error) => {
                        state.registry_error = Some(format!("Could not read trash stores: {error}"))
                    }
                }
                if before != state.registry_error {
                    cx.notify();
                }
            });
        })
        .detach();
    });
}

impl TrashState {
    fn cancel_automatic(&self) {
        self.cancellation.fetch_add(1, Ordering::Relaxed);
    }

    fn start_disk(&mut self, location: StoreLocation, cx: &mut Context<Self>) {
        let disk = self.disks.entry(location.clone()).or_default();
        if disk.busy {
            return;
        }
        disk.busy = true;
        let manual = std::mem::take(&mut disk.manual);
        disk.manual_running = !manual.is_empty();
        let previous = disk.snapshot.clone();
        let now = cx.background_executor().now();
        let app = cx.global::<TrashApp>();
        let open = app.opening
            || app
                .window
                .is_some_and(|window| cx.windows().contains(&window.into()));
        let held = auto_delete_held(
            open,
            now - self.launched,
            self.changed.map(|changed| now - changed),
        );
        let automatic =
            (!held && manual.is_empty()).then(|| cx.global::<SettingsGlobal>().0.fief_trash);
        let cancellation = self.cancellation.clone();
        let generation = cancellation.load(Ordering::Relaxed);
        let stores = self.stores.clone();
        let store = location.clone();
        let work = cx
            .background_executor()
            .spawn_with_priority(Priority::Low, async move {
                let cancelled = || cancellation.load(Ordering::Relaxed) != generation;
                scan_disk(&stores, &store, &previous, manual, automatic, cancelled)
            });
        cx.spawn(async move |state, cx| {
            let snapshot = work.await;
            let _ = state.update(cx, |state, cx| {
                let Some(disk) = state.disks.get_mut(&location) else {
                    return;
                };
                let changed = *disk.snapshot != snapshot || disk.manual_running;
                disk.busy = false;
                disk.manual_running = false;
                if changed {
                    disk.snapshot = Arc::new(snapshot);
                    state.publish(cx);
                } else if disk.snapshot.visible_entries().is_empty() {
                    cx.notify();
                }
                if state
                    .disks
                    .get(&location)
                    .is_some_and(|disk| !disk.manual.is_empty())
                {
                    state.start_disk(location, cx);
                }
            });
        })
        .detach();
    }

    fn submit(&mut self, entries: Vec<TrashEntry>, action: ManualAction, cx: &mut Context<Self>) {
        let mut locations = HashSet::new();
        for entry in entries {
            let store = entry.store().clone();
            self.disks
                .entry(store.clone())
                .or_default()
                .manual
                .push((entry, action));
            locations.insert(store);
        }
        for store in locations {
            self.start_disk(store, cx);
        }
        cx.notify();
    }

    fn working(&self) -> bool {
        self.disks.values().any(Disk::working)
    }

    fn publish(&mut self, cx: &mut Context<Self>) {
        let mut count = 0;
        let mut total = 0u64;
        let mut incomplete = false;
        let mut lines = Vec::new();
        for (store, disk) in &self.disks {
            let entries = disk.snapshot.visible_entries();
            if entries.is_empty() {
                continue;
            }
            let bytes = entries
                .iter()
                .filter_map(|entry| entry.size)
                .fold(0u64, u64::saturating_add);
            let unknown = entries.iter().any(|entry| entry.size.is_none());
            incomplete |= unknown;
            count += entries.len();
            total = total.saturating_add(bytes);
            lines.push(format!(
                "{} — {}{}",
                disk_name(store),
                format_bytes(bytes),
                if unknown { "+" } else { "" }
            ));
        }
        lines.sort_unstable();
        let status = (count > 0).then(|| Status {
            label: format!(
                "Trash {}{}",
                format_bytes(total),
                if incomplete { "+" } else { "" }
            ),
            tooltip: format!(
                "Fief Trash · {count} item{}\n{}",
                if count == 1 { "" } else { "s" },
                lines.join("\n")
            ),
        });
        if self.status != status {
            self.status = status;
            let _ = self.main.update(cx, |_, _, cx| cx.notify());
        }
        cx.notify();
    }
}

fn disk_name(store: &StoreLocation) -> String {
    store.mount().map_or_else(
        || "Home disk".to_owned(),
        |mount| mount.display().to_string(),
    )
}

fn scan_disk(
    stores: &TrashStores,
    store: &StoreLocation,
    previous: &DiskSnapshot,
    manual: Vec<(TrashEntry, ManualAction)>,
    automatic: Option<FiefTrashSettings>,
    cancelled: impl Fn() -> bool,
) -> DiskSnapshot {
    let now = SystemTime::now();
    let mut snapshot = DiskSnapshot {
        automatic_errors: previous.automatic_errors.clone(),
        manual_errors: if manual.is_empty() {
            previous.manual_errors.clone()
        } else {
            Vec::new()
        },
        ..DiskSnapshot::default()
    };
    let mut changed_items = HashSet::new();
    for (entry, action) in manual {
        changed_items.insert(entry.id().to_owned());
        let (verb, result) = match action {
            ManualAction::Restore => ("restore", stores.restore(&entry)),
            ManualAction::Delete => ("delete", stores.purge(&entry, || false)),
        };
        if let Err(error) = result {
            snapshot.manual_errors.push(format!(
                "Could not {verb} {} — {error}",
                entry.original().display()
            ));
        }
    }
    let previous_entries: HashMap<_, _> = previous
        .entries
        .iter()
        .map(|item| (item.entry.id(), item))
        .collect();
    let listing = match stores.refresh_store(
        store,
        |id| previous_entries.get(id).map(|item| &item.entry),
        automatic.map(|_| now),
        &cancelled,
    ) {
        Ok(listing) => listing,
        Err(error) => {
            snapshot.entries = previous.entries.clone();
            snapshot.store_unavailable = true;
            snapshot
                .errors
                .push(format!("{} — {error}", disk_name(store)));
            return snapshot;
        }
    };
    snapshot.errors.extend(listing.errors);
    snapshot.entries = listing
        .entries
        .into_iter()
        .map(|entry| {
            let (size, size_error) = previous_entries
                .get(entry.id())
                .filter(|old| old.size_error.is_some() || !changed_items.contains(entry.id()))
                .map_or_else(
                    || measure_size(&entry),
                    |old| (old.size, old.size_error.clone()),
                );
            MeasuredEntry {
                entry,
                size,
                size_error,
            }
        })
        .collect();
    let present: HashSet<_> = snapshot
        .entries
        .iter()
        .map(|item| item.entry.id())
        .collect();
    snapshot
        .automatic_errors
        .retain(|(id, _)| present.contains(id.as_str()));
    let free = if snapshot.entries.is_empty() {
        None
    } else {
        match stores.free_space(store) {
            Ok(free) => Some(free),
            Err(error) => {
                snapshot.errors.push(format!(
                    "Could not read free space on {} — {error}",
                    disk_name(store)
                ));
                None
            }
        }
    };
    if let Some(settings) = automatic
        && !snapshot.entries.is_empty()
        && !cancelled()
    {
        auto_delete(stores, free, settings, now, &cancelled, &mut snapshot);
    }
    snapshot
}

fn measure_size(entry: &TrashEntry) -> (Option<u64>, Option<String>) {
    match entry.allocated_size() {
        Ok(size) => (Some(size), None),
        Err(error) => (None, Some(error.to_string())),
    }
}

fn auto_delete(
    stores: &TrashStores,
    free: Option<u64>,
    settings: FiefTrashSettings,
    now: SystemTime,
    cancelled: &impl Fn() -> bool,
    snapshot: &mut DiskSnapshot,
) {
    let candidates: Vec<_> = snapshot
        .entries
        .iter()
        .map(|item| DeletionCandidate {
            put_at: item.entry.put_at(),
            bytes: item.size,
            failed_before: snapshot
                .automatic_errors
                .iter()
                .any(|(id, _)| id == item.entry.id()),
        })
        .collect();
    let mut removed = HashSet::new();
    for index in select_for_disk(&candidates, free, settings, now) {
        if cancelled() {
            break;
        }
        let item = &mut snapshot.entries[index];
        let entry = &item.entry;
        snapshot.automatic_errors.retain(|(id, _)| id != entry.id());
        match stores.purge(entry, cancelled) {
            Ok(()) => {
                removed.insert(entry.id().to_owned());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                removed.insert(entry.id().to_owned());
            }
            Err(error) => {
                // The failed attempt may already have removed part of the tree.
                if item.size.is_some() {
                    (item.size, item.size_error) = measure_size(entry);
                }
                if error.kind() != io::ErrorKind::Interrupted {
                    snapshot.automatic_errors.push((
                        entry.id().to_owned(),
                        format!("Could not delete {} — {error}", entry.original().display()),
                    ));
                }
            }
        }
    }
    snapshot
        .entries
        .retain(|item| !removed.contains(item.entry.id()));
}
