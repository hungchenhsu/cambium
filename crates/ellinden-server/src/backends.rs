//! Named backend instances and per-generation routing (ADR-0026).
//!
//! Every backend call names a backend repository ID, `<tenant>/<repo>/g<n>`,
//! which identifies one generation. The store records the instance that holds
//! each generation and refuses to change it, so a route, once read, stays valid
//! for the life of the process.

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, RwLock},
};

use ellinden_backend::{Backend, BackendError, BackendRepositoryId};
use ellinden_protocol::{ApiError, ErrorCode, RepositoryId, TenantId};

use crate::service::{App, internal, store_error};

/// The instance that the single-backend configuration describes.
pub use ellinden_store::DEFAULT_INSTANCE;

/// 1 to 63 lowercase ASCII letters, digits and `-`, starting with a letter or
/// digit: the rule the metadata store also enforces.
pub fn valid_instance_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Routes are immutable, so the cache only needs a bound on its size.
const MAX_ROUTES: usize = 65_536;

/// Connects to one instance and runs its startup checks, such as
/// `EnrouteBackend::connect`. `BackendError::Unavailable` means the instance
/// could not be reached; any other error means it answered and failed a check
/// (an attempt that panics counts as `BackendError::Internal`).
pub type Connector = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Arc<dyn Backend>, BackendError>> + Send>>
        + Send
        + Sync,
>;

/// An instance's state (ADR-0026). Until its checks pass, an instance gets no
/// call other than the checks, and its hook calls are refused.
#[derive(Clone)]
enum Slot {
    Ready(Arc<dyn Backend>),
    /// Its checks have not passed yet; a background task retries them.
    Waiting(Connector),
    /// Reached after startup and lacks a capability: only a restart that
    /// passes the checks makes it usable.
    Refused,
}

pub struct Backends {
    instances: BTreeMap<String, RwLock<Slot>>,
    routes: Mutex<HashMap<String, String>>,
    /// The last retry failure logged for each instance, so a failure that
    /// repeats is logged once.
    logged: Mutex<HashMap<String, String>>,
}

/// The longest one attempt at an instance's checks may take before it counts
/// as unreachable.
pub const CHECK_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Runs every connector at once, each within `CHECK_LIMIT`.
async fn attempt_all(
    connectors: Vec<(String, Connector)>,
) -> Vec<(String, Connector, Result<Arc<dyn Backend>, BackendError>)> {
    let tasks: Vec<_> = connectors
        .into_iter()
        .map(|(name, connector)| {
            let attempt = tokio::spawn(tokio::time::timeout(CHECK_LIMIT, connector()));
            (name, connector, attempt)
        })
        .collect();
    let mut outcomes = Vec::new();
    for (name, connector, attempt) in tasks {
        let outcome = match attempt.await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_elapsed)) => Err(BackendError::Unavailable),
            Err(_panicked) => Err(BackendError::Internal),
        };
        outcomes.push((name, connector, outcome));
    }
    outcomes
}

/// The checks that `EnrouteBackend::connect` runs report a missing capability
/// as an invalid request naming it.
fn lacks_capability(error: &BackendError) -> bool {
    matches!(
        error,
        BackendError::InvalidRequest { field, .. }
            if field == "durable_seal" || field == "durable_ref_creation"
    )
}

/// What `Backends::connect` found at startup.
pub enum Startup {
    Ready,
    Unreachable,
}

impl Backends {
    /// Instances that are already connected. At least one is required.
    pub fn new(instances: BTreeMap<String, Arc<dyn Backend>>) -> Result<Self, ApiError> {
        Self::from_slots(
            instances
                .into_iter()
                .map(|(name, backend)| (name, Slot::Ready(backend)))
                .collect(),
        )
    }

    fn from_slots(slots: BTreeMap<String, Slot>) -> Result<Self, ApiError> {
        if slots.is_empty() {
            return Err(ApiError::invalid(
                "backends",
                "Configure at least one backend instance",
            ));
        }
        Ok(Self {
            instances: slots
                .into_iter()
                .map(|(name, slot)| (name, RwLock::new(slot)))
                .collect(),
            routes: Mutex::new(HashMap::new()),
            logged: Mutex::new(HashMap::new()),
        })
    }

    /// Connects every instance. An instance that cannot be reached does not
    /// stop startup: it waits for a background task to retry its checks. One
    /// that answers and fails any check stops startup with that error.
    pub async fn connect(
        connectors: BTreeMap<String, Connector>,
    ) -> Result<(Self, BTreeMap<String, Startup>), BackendError> {
        let mut slots = BTreeMap::new();
        let mut report = BTreeMap::new();
        // Instances are checked at once, so one slow instance delays startup
        // by at most one attempt.
        for (name, connector, outcome) in attempt_all(connectors.into_iter().collect()).await {
            match outcome {
                Ok(backend) => {
                    slots.insert(name.clone(), Slot::Ready(backend));
                    report.insert(name, Startup::Ready);
                }
                Err(BackendError::Unavailable) => {
                    slots.insert(name.clone(), Slot::Waiting(connector));
                    report.insert(name, Startup::Unreachable);
                }
                Err(error) => return Err(error),
            }
        }
        let backends = Self::from_slots(slots).map_err(|_| BackendError::Internal)?;
        Ok((backends, report))
    }

    /// One instance named `default`, as configured before ADR-0026.
    pub fn single(backend: Arc<dyn Backend>) -> Self {
        Self::new(BTreeMap::from([(DEFAULT_INSTANCE.to_owned(), backend)])).expect("one instance")
    }

    fn slot(&self, instance: &str) -> Option<Slot> {
        self.instances.get(instance).map(|slot| {
            slot.read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        })
    }

    /// The backend of an instance whose checks have passed.
    pub fn get(&self, instance: &str) -> Option<Arc<dyn Backend>> {
        match self.slot(instance)? {
            Slot::Ready(backend) => Some(backend),
            Slot::Waiting(_) | Slot::Refused => None,
        }
    }

    /// Whether the configuration names the instance, available or not.
    pub fn contains(&self, instance: &str) -> bool {
        self.instances.contains_key(instance)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.instances.keys().map(String::as_str)
    }

    /// Retries the checks of every instance that has not been reached, and
    /// logs each change. Returns the instances that became ready.
    pub async fn retry_unavailable(&self) -> Vec<String> {
        let waiting = self
            .instances
            .keys()
            .filter_map(|name| match self.slot(name) {
                Some(Slot::Waiting(connector)) => Some((name.clone(), connector)),
                _ => None,
            })
            .collect();
        let mut ready = Vec::new();
        for (name, _, outcome) in attempt_all(waiting).await {
            let next = match outcome {
                Ok(backend) => {
                    eprintln!(
                        "ellinden: backend instance {name} is reachable and passed its checks"
                    );
                    ready.push(name.clone());
                    Slot::Ready(backend)
                }
                Err(BackendError::Unavailable) => continue,
                // Only a missing capability is permanent; any other failure,
                // such as a connection reset during a restart, is retried.
                Err(error) if lacks_capability(&error) => {
                    eprintln!(
                        "ellinden: backend instance {name} lacks a capability Ellinden needs ({error}); it stays unavailable until a restart passes its checks"
                    );
                    Slot::Refused
                }
                Err(error) => {
                    let message = error.to_string();
                    let repeated = self
                        .logged
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(name.clone(), message.clone())
                        .is_some_and(|last| last == message);
                    if !repeated {
                        eprintln!(
                            "ellinden: backend instance {name} answered but its checks failed ({message}); will retry"
                        );
                    }
                    continue;
                }
            };
            if let Some(slot) = self.instances.get(&name) {
                *slot
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
            }
        }
        ready
    }

    /// The instances whose checks have not passed, for the log.
    pub fn unavailable(&self) -> Vec<String> {
        self.names()
            .filter(|name| self.get(name).is_none())
            .map(str::to_owned)
            .collect()
    }

    /// Whether every available instance reports a capability. This guard is
    /// not the first check: `EnrouteBackend::connect` probes the capabilities
    /// that ADR-0013 and ADR-0015 require before an instance becomes
    /// available, and an unavailable instance receives no call. With no
    /// instance available it holds, and `backend_for` refuses the call.
    pub fn all(&self, capability: impl Fn(&ellinden_backend::Capabilities) -> bool) -> bool {
        self.names()
            .filter_map(|name| self.get(name))
            .all(|backend| capability(&backend.capabilities()))
    }

    fn cached(&self, id: &BackendRepositoryId) -> Option<String> {
        self.routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(id.as_str())
            .cloned()
    }

    fn remember(&self, id: &BackendRepositoryId, instance: &str) {
        let mut routes = self
            .routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if routes.len() >= MAX_ROUTES {
            routes.clear();
        }
        routes.insert(id.as_str().to_owned(), instance.to_owned());
    }
}

/// Splits a backend repository ID into the generation it names.
pub fn generation_of(id: &BackendRepositoryId) -> Option<(TenantId, RepositoryId, i64)> {
    let mut parts = id.as_str().split('/');
    let (Some(tenant), Some(repository), Some(generation), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let number: i64 = generation.strip_prefix('g')?.parse().ok()?;
    if number <= 0 || format!("g{number}") != generation {
        return None;
    }
    Some((tenant.parse().ok()?, repository.parse().ok()?, number))
}

impl App {
    /// The backend that holds the generation `id` names. A generation on an
    /// instance this process does not have answers `backend_unavailable`.
    pub async fn backend_for(
        &self,
        id: &BackendRepositoryId,
    ) -> Result<Arc<dyn Backend>, ApiError> {
        let instance = self.instance_for(id).await?;
        self.backends
            .get(&instance)
            .ok_or_else(|| ApiError::new(ErrorCode::BackendUnavailable))
    }

    /// Whether a failure is work that waits for the repository's instance:
    /// the instance has not passed its checks, so the work is deferred to a
    /// later pass instead of being reported (ADR-0026). Every generation of a
    /// repository is on its active generation's instance today, because
    /// compaction copies within one instance; a move between instances must
    /// revisit this.
    pub(crate) async fn waits_for_instance(
        &self,
        record: &ellinden_store::RepositoryRecord,
        error: &ApiError,
    ) -> bool {
        if error.code != ErrorCode::BackendUnavailable {
            return false;
        }
        let Ok(id) = crate::service::backend_id(record) else {
            return false;
        };
        match self.instance_for(&id).await {
            Ok(instance) => self.backends.get(&instance).is_none(),
            Err(_) => false,
        }
    }

    /// The backend for a call that names two generations, such as `copy_refs`,
    /// which works within one instance (ADR-0007).
    pub async fn same_instance(
        &self,
        source: &BackendRepositoryId,
        destination: &BackendRepositoryId,
    ) -> Result<Arc<dyn Backend>, ApiError> {
        if self.instance_for(source).await? != self.instance_for(destination).await? {
            return Err(internal());
        }
        self.backend_for(source).await
    }

    /// Startup refuses a configuration that lacks an instance holding a
    /// generation that is not deleted, or the instance for new repositories.
    pub async fn check_instances_configured(&self) -> Result<(), ApiError> {
        if let Some(name) = self
            .backends
            .names()
            .find(|name| !self.has_public_url(name))
        {
            return Err(ApiError::invalid(
                &format!("backends.{name}.public_git_url"),
                "Every backend instance needs a public Git URL",
            ));
        }
        if !self.backends.contains(&self.new_repositories) {
            return Err(ApiError::invalid(
                "new_repositories",
                &format!(
                    "New repositories go to {}, which is not a configured backend instance",
                    self.new_repositories
                ),
            ));
        }
        let missing: Vec<String> = self
            .store
            .deployment_generation_instances()
            .await
            .map_err(store_error)?
            .into_iter()
            .filter(|name| !self.backends.contains(name))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let hint = if missing.iter().any(|name| name == DEFAULT_INSTANCE) {
            "; the top-level backend fields configure the instance named default"
        } else {
            ""
        };
        Err(ApiError::invalid(
            "backends",
            &format!(
                "Repositories have generations on the backend instances {}, which the configuration omits{hint}",
                missing.join(", ")
            ),
        ))
    }

    /// The instance recorded for the generation `id` names.
    pub async fn instance_for(&self, id: &BackendRepositoryId) -> Result<String, ApiError> {
        Ok(match self.backends.cached(id) {
            Some(instance) => instance,
            None => {
                let (tenant, repository, generation) = generation_of(id).ok_or_else(internal)?;
                let instance = self
                    .store
                    .generation_instance(&tenant, &repository, generation)
                    .await
                    .map_err(|error| match store_error(error) {
                        // Backend IDs come from the store, so a missing row is
                        // corruption, not a missing repository.
                        error if error.code == ErrorCode::NotFound => internal(),
                        error => error,
                    })?;
                self.backends.remember(id, &instance);
                instance
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(value: &str) -> BackendRepositoryId {
        value.to_owned().try_into().unwrap()
    }

    #[test]
    fn only_canonical_generation_ids_route() {
        let tenant = TenantId::new();
        let repository = RepositoryId::new();
        let good = id(&format!("{tenant}/{repository}/g12"));
        assert_eq!(
            generation_of(&good),
            Some((tenant.clone(), repository.clone(), 12))
        );
        for bad in [
            format!("{tenant}/{repository}/g0"),
            format!("{tenant}/{repository}/g012"),
            format!("{tenant}/{repository}/gx"),
            format!("{tenant}/{repository}/12"),
            format!("{tenant}/{repository}"),
            format!("{tenant}/{repository}/g1/extra"),
            format!("{repository}/{tenant}/g1"),
        ] {
            assert_eq!(generation_of(&id(&bad)), None, "{bad}");
        }
    }
}
