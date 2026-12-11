//! Named backend instances and per-generation routing (ADR-0026).
//!
//! Every backend call names a backend repository ID, `<tenant>/<repo>/g<n>`,
//! which identifies one generation. The store records the instance that holds
//! each generation and refuses to change it, so a route, once read, stays valid
//! for the life of the process.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

use cambium_backend::{Backend, BackendRepositoryId};
use cambium_protocol::{ApiError, ErrorCode, RepositoryId, TenantId};

use crate::service::{App, internal, store_error};

/// The instance that the single-backend configuration describes.
pub use cambium_store::DEFAULT_INSTANCE;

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

pub struct Backends {
    instances: BTreeMap<String, Arc<dyn Backend>>,
    routes: Mutex<HashMap<String, String>>,
}

impl Backends {
    /// At least one instance is required.
    pub fn new(instances: BTreeMap<String, Arc<dyn Backend>>) -> Result<Self, ApiError> {
        if instances.is_empty() {
            return Err(ApiError::invalid(
                "backends",
                "Configure at least one backend instance",
            ));
        }
        Ok(Self {
            instances,
            routes: Mutex::new(HashMap::new()),
        })
    }

    /// One instance named `default`, as configured before ADR-0026.
    pub fn single(backend: Arc<dyn Backend>) -> Self {
        Self {
            instances: BTreeMap::from([(DEFAULT_INSTANCE.to_owned(), backend)]),
            routes: Mutex::new(HashMap::new()),
        }
    }

    pub fn get(&self, instance: &str) -> Option<&Arc<dyn Backend>> {
        self.instances.get(instance)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Arc<dyn Backend>)> {
        self.instances
            .iter()
            .map(|(name, backend)| (name.as_str(), backend))
    }

    /// Whether every configured instance reports a capability. This guard is
    /// not the first check: `EnrouteBackend::connect` probes the capabilities
    /// that ADR-0013 and ADR-0015 require before the server uses a backend.
    pub fn all(&self, capability: impl Fn(&cambium_backend::Capabilities) -> bool) -> bool {
        self.instances
            .values()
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
            .cloned()
            .ok_or_else(|| ApiError::new(ErrorCode::BackendUnavailable))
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
        if let Some((name, _)) = self
            .backends
            .iter()
            .find(|(name, _)| !self.has_public_url(name))
        {
            return Err(ApiError::invalid(
                &format!("backends.{name}.public_git_url"),
                "Every backend instance needs a public Git URL",
            ));
        }
        if self.backends.get(&self.new_repositories).is_none() {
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
            .filter(|name| self.backends.get(name).is_none())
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
