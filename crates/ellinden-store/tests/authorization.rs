use ellinden_protocol::{ErrorCode, IdentityKind, Principal, Scope};
use ellinden_store::{
    Bootstrap, ConnectAgent, CreateIdentity, MintToken, Store, StoreError, TokenHash, TokenSettings,
};
use std::sync::Arc;

use ellinden_store::compaction::CompactionStore;

mod common;
use common::TestDatabase;

const NOW: i64 = 1_800_000_000_000;

async fn database() -> (TestDatabase, Arc<dyn CompactionStore>) {
    let database = TestDatabase::new().await;
    let store = database.open(TokenSettings::default()).await;
    (database, store)
}

async fn bootstrap(store: &dyn Store, slug: &str, hash: u8) -> Principal {
    store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: slug.into(),
                human_name: "Operator".into(),
                token_hash: TokenHash([hash; 32]),
                expires_at_ms: NOW + 86_400_000,
            },
            NOW,
        )
        .await
        .unwrap()
}

fn mint(principal: &Principal, hash: u8) -> MintToken {
    MintToken {
        identity_id: principal.actor.identity_id.clone(),
        token_hash: TokenHash([hash; 32]),
        scope: principal.scope,
        repositories: principal.repositories.clone(),
        expires_at_ms: principal.expires_at_ms,
    }
}

fn assert_code<T>(result: Result<T, StoreError>, expected: ErrorCode) {
    match result {
        Ok(_) => panic!("expected {expected:?}"),
        Err(error) => assert_eq!(error.code(), expected, "{error:?}"),
    }
}

#[tokio::test]
async fn tenant_scoped_methods_do_not_read_or_change_another_tenant() {
    let (_directory, store) = database().await;
    let a = bootstrap(&*store, "a", 1).await;
    let b = bootstrap(&*store, "b", 2).await;
    let repo = store
        .reserve_repository(&b, "project", "main", NOW)
        .await
        .unwrap();
    assert_code(
        store.get_identity(&a.tenant_id, &b.actor.identity_id).await,
        ErrorCode::NotFound,
    );
    assert_code(
        store.get_repository(&a.tenant_id, &repo.id).await,
        ErrorCode::NotFound,
    );
    assert_code(
        store.mark_repository_ready(&a, &repo.id, NOW).await,
        ErrorCode::NotFound,
    );
    assert_code(
        store.disable_identity(&a, &b.actor.identity_id, NOW).await,
        ErrorCode::NotFound,
    );
    assert_code(
        store.revoke_token(&a, &b.token_id, NOW).await,
        ErrorCode::NotFound,
    );
    let mut input = mint(&a, 3);
    input.identity_id = b.actor.identity_id.clone();
    assert_code(store.mint_token(&a, &input, NOW).await, ErrorCode::NotFound);
    assert_code(
        store
            .deployment_issue_human_token(&a.tenant_id, &input, NOW)
            .await,
        ErrorCode::NotFound,
    );
    assert_code(
        store
            .create_identity(
                &a,
                &CreateIdentity {
                    kind: IdentityKind::Agent,
                    name: "Agent".into(),
                    owner_id: Some(b.actor.identity_id.clone()),
                },
                NOW,
            )
            .await,
        ErrorCode::NotFound,
    );
    let mut input = mint(&a, 4);
    input.repositories = Some(vec![repo.id.clone()]);
    assert_code(store.mint_token(&a, &input, NOW).await, ErrorCode::NotFound);
    assert!(
        store
            .deployment_authenticate(TokenHash([2; 32]), NOW + 1)
            .await
            .is_ok()
    );
    assert_eq!(
        store
            .get_repository(&b.tenant_id, &repo.id)
            .await
            .unwrap()
            .state,
        "creating"
    );
}

#[tokio::test]
async fn delegation_cannot_expand_scope_repositories_or_expiry() {
    let (_directory, store) = database().await;
    let root = bootstrap(&*store, "tenant", 1).await;
    let one = store
        .reserve_repository(&root, "one", "main", NOW)
        .await
        .unwrap();
    let two = store
        .reserve_repository(&root, "two", "main", NOW)
        .await
        .unwrap();
    let mut input = mint(&root, 2);
    input.scope = Scope::RepoWrite;
    input.repositories = Some(vec![one.id.clone()]);
    input.expires_at_ms = NOW + 10_000;
    let child = store.mint_token(&root, &input, NOW).await.unwrap();
    let mut input = mint(&child, 3);
    input.scope = Scope::RepoAdmin;
    assert_code(
        store.mint_token(&child, &input, NOW).await,
        ErrorCode::PermissionDenied,
    );
    input.scope = Scope::RepoRead;
    input.expires_at_ms += 1;
    assert_code(
        store.mint_token(&child, &input, NOW).await,
        ErrorCode::PermissionDenied,
    );
    input.expires_at_ms -= 1;
    input.repositories = None;
    assert_code(
        store.mint_token(&child, &input, NOW).await,
        ErrorCode::PermissionDenied,
    );
    input.repositories = Some(vec![two.id.clone()]);
    assert_code(
        store.mint_token(&child, &input, NOW).await,
        ErrorCode::PermissionDenied,
    );
    input.repositories = Some(vec![]);
    let grandchild = store.mint_token(&child, &input, NOW).await.unwrap();
    assert!(!grandchild.can_see(&one.id));
    assert_eq!(
        grandchild
            .require_repository(&one.id, Scope::RepoAdmin)
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        child
            .require_repository(&one.id, Scope::RepoAdmin)
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    assert_code(
        store.reserve_repository(&child, "three", "main", NOW).await,
        ErrorCode::PermissionDenied,
    );
    assert_code(
        store
            .mint_token(
                &root,
                &MintToken {
                    expires_at_ms: NOW,
                    ..mint(&root, 4)
                },
                NOW,
            )
            .await,
        ErrorCode::InvalidRequest,
    );
}

#[tokio::test]
async fn agent_admin_cannot_become_human_or_create_a_system_identity() {
    let (_directory, store) = database().await;
    let human = bootstrap(&*store, "tenant", 1).await;
    let agent = store
        .create_identity(
            &human,
            &CreateIdentity {
                kind: IdentityKind::Agent,
                name: "Agent".into(),
                owner_id: Some(human.actor.identity_id.clone()),
            },
            NOW,
        )
        .await
        .unwrap();
    let input = MintToken {
        identity_id: agent.id.clone(),
        ..mint(&human, 2)
    };
    let admin = store.mint_token(&human, &input, NOW).await.unwrap();
    assert_eq!(admin.actor.kind, IdentityKind::Agent);
    assert_eq!(agent.created_by, human.actor);
    assert_code(
        store.mint_token(&admin, &mint(&human, 3), NOW).await,
        ErrorCode::PermissionDenied,
    );
    let other_human = store
        .create_identity(
            &admin,
            &CreateIdentity {
                kind: IdentityKind::Human,
                name: "Other human".into(),
                owner_id: None,
            },
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(other_human.created_by.kind, IdentityKind::Agent);
    let input = MintToken {
        identity_id: other_human.id,
        ..mint(&admin, 4)
    };
    assert_code(
        store.mint_token(&admin, &input, NOW).await,
        ErrorCode::PermissionDenied,
    );
    assert_code(
        store
            .create_identity(
                &admin,
                &CreateIdentity {
                    kind: IdentityKind::System,
                    name: "System".into(),
                    owner_id: None,
                },
                NOW,
            )
            .await,
        ErrorCode::InvalidRequest,
    );
    let input = MintToken {
        identity_id: agent.id,
        ..mint(&admin, 5)
    };
    assert_code(
        store
            .deployment_issue_human_token(&human.tenant_id, &input, NOW)
            .await,
        ErrorCode::InvalidRequest,
    );
}

#[tokio::test]
async fn ancestor_revocation_invalidates_descendants_and_stale_principals() {
    let (_directory, store) = database().await;
    let root = bootstrap(&*store, "tenant", 1).await;
    let child = store.mint_token(&root, &mint(&root, 2), NOW).await.unwrap();
    let grandchild = store
        .mint_token(&child, &mint(&child, 3), NOW)
        .await
        .unwrap();
    store
        .revoke_token(&root, &child.token_id, NOW + 1)
        .await
        .unwrap();
    for hash in [2, 3] {
        assert_code(
            store
                .deployment_authenticate(TokenHash([hash; 32]), NOW + 1)
                .await,
            ErrorCode::Unauthenticated,
        );
    }
    assert_code(
        store
            .mint_token(&grandchild, &mint(&grandchild, 4), NOW + 1)
            .await,
        ErrorCode::Unauthenticated,
    );
    assert_code(
        store
            .reserve_repository(&grandchild, "project", "main", NOW + 1)
            .await,
        ErrorCode::Unauthenticated,
    );
    assert!(
        store
            .deployment_authenticate(TokenHash([1; 32]), NOW + 1)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn revoking_one_delegation_preserves_a_siblings_lifetime() {
    let (_directory, store) = database().await;
    let root = bootstrap(&*store, "tenant", 1).await;
    let first = store.mint_token(&root, &mint(&root, 2), NOW).await.unwrap();
    let sibling = store.mint_token(&root, &mint(&root, 3), NOW).await.unwrap();
    let deadline = NOW + 10_000;
    let input = MintToken {
        expires_at_ms: deadline,
        ..mint(&sibling, 4)
    };
    let child = store.mint_token(&sibling, &input, NOW).await.unwrap();
    store
        .revoke_token(&root, &first.token_id, NOW + 1)
        .await
        .unwrap();

    assert_code(
        store
            .deployment_authenticate(TokenHash([2; 32]), NOW + 1)
            .await,
        ErrorCode::Unauthenticated,
    );
    let resolved = store
        .deployment_authenticate(input.token_hash, deadline - 1)
        .await
        .unwrap();
    assert_eq!(resolved.token_id, child.token_id);
    assert_code(
        store
            .deployment_authenticate(input.token_hash, deadline)
            .await,
        ErrorCode::Unauthenticated,
    );
}

#[tokio::test]
async fn disabled_ancestor_identity_invalidates_other_identity_descendants() {
    let (_directory, store) = database().await;
    let human = bootstrap(&*store, "tenant", 1).await;
    let agent = store
        .create_identity(
            &human,
            &CreateIdentity {
                kind: IdentityKind::Agent,
                name: "Agent".into(),
                owner_id: Some(human.actor.identity_id.clone()),
            },
            NOW,
        )
        .await
        .unwrap();
    let agent_token = store
        .mint_token(
            &human,
            &MintToken {
                identity_id: agent.id.clone(),
                ..mint(&human, 2)
            },
            NOW,
        )
        .await
        .unwrap();
    store
        .disable_identity(&human, &human.actor.identity_id, NOW + 1)
        .await
        .unwrap();
    assert_code(
        store
            .deployment_authenticate(TokenHash([2; 32]), NOW + 1)
            .await,
        ErrorCode::Unauthenticated,
    );
    assert_code(
        store
            .create_identity(
                &agent_token,
                &CreateIdentity {
                    kind: IdentityKind::Human,
                    name: "New human".into(),
                    owner_id: None,
                },
                NOW + 1,
            )
            .await,
        ErrorCode::Unauthenticated,
    );
    assert!(
        store
            .get_identity(&human.tenant_id, &agent.id)
            .await
            .unwrap()
            .disabled_at_ms
            .is_none()
    );
}

#[tokio::test]
async fn kind_lifetime_and_chain_depth_are_checked_before_insertion() {
    let directory = TestDatabase::new().await;
    let store = directory
        .open(TokenSettings {
            agent_max_lifetime_ms: 1_000,
            max_delegation_depth: 2,
            ..TokenSettings::default()
        })
        .await;
    let root = bootstrap(&*store, "tenant", 1).await;
    let agent = store
        .create_identity(
            &root,
            &CreateIdentity {
                kind: IdentityKind::Agent,
                name: "Agent".into(),
                owner_id: Some(root.actor.identity_id.clone()),
            },
            NOW,
        )
        .await
        .unwrap();
    let mut input = MintToken {
        identity_id: agent.id,
        ..mint(&root, 2)
    };
    assert_code(
        store.mint_token(&root, &input, NOW).await,
        ErrorCode::InvalidRequest,
    );
    input.expires_at_ms = NOW + 1_000;
    let child = store.mint_token(&root, &input, NOW).await.unwrap();
    assert_code(
        store.mint_token(&child, &mint(&child, 3), NOW).await,
        ErrorCode::InvalidRequest,
    );
    assert!(
        store
            .deployment_authenticate(TokenHash([2; 32]), NOW + 999)
            .await
            .is_ok()
    );
    assert_code(
        store
            .deployment_authenticate(TokenHash([2; 32]), NOW + 1_000)
            .await,
        ErrorCode::Unauthenticated,
    );
}

#[tokio::test]
async fn records_survive_reopen_and_repository_names_are_tenant_scoped() {
    let (directory, store) = database().await;
    let a = bootstrap(&*store, "a", 1).await;
    let b = bootstrap(&*store, "b", 2).await;
    let one = store
        .reserve_repository(&a, "project", "main", NOW)
        .await
        .unwrap();
    let two = store
        .reserve_repository(&b, "project", "main", NOW)
        .await
        .unwrap();
    assert_ne!(one.backend_id(), two.backend_id());
    assert_eq!(one.created_by, a.actor);
    assert_code(
        store.reserve_repository(&a, "project", "main", NOW).await,
        ErrorCode::AlreadyExists,
    );
    for branch in [
        "HEAD", "", "x..y", "/main", "main/", ".hidden", "x.lock", "main@{0}", "x\n",
    ] {
        assert_code(
            store.reserve_repository(&a, "invalid", branch, NOW).await,
            ErrorCode::InvalidRequest,
        );
    }
    store
        .mark_repository_ready(&a, &one.id, NOW + 1)
        .await
        .unwrap();
    let unicode = store
        .reserve_repository(&a, "unicode", "topic/\u{fffd}", NOW)
        .await
        .unwrap();
    assert_eq!(unicode.default_branch, "topic/\u{fffd}");
    store.close().await;
    let store = directory.open(TokenSettings::default()).await;
    assert_eq!(
        store
            .get_repository(&a.tenant_id, &one.id)
            .await
            .unwrap()
            .state,
        "ready"
    );
    assert_eq!(
        store
            .deployment_authenticate(TokenHash([1; 32]), NOW + 2)
            .await
            .unwrap()
            .actor,
        a.actor
    );
}

#[tokio::test]
async fn caller_cannot_forge_identity_kind_scope_or_restrictions_on_a_principal() {
    let (_directory, store) = database().await;
    let root = bootstrap(&*store, "tenant", 1).await;
    let mut input = mint(&root, 2);
    input.scope = Scope::RepoRead;
    input.repositories = Some(vec![]);
    let mut forged = store.mint_token(&root, &input, NOW).await.unwrap();
    forged.scope = Scope::TenantAdmin;
    forged.repositories = None;
    forged.actor.kind = IdentityKind::System;
    assert_code(
        store
            .reserve_repository(&forged, "project", "main", NOW)
            .await,
        ErrorCode::PermissionDenied,
    );
    assert_code(
        store.mint_token(&forged, &mint(&forged, 3), NOW).await,
        ErrorCode::PermissionDenied,
    );
}

fn connect(slug: &str, human: Option<&str>, agent: &str, hash: u8) -> ConnectAgent {
    ConnectAgent {
        tenant_slug: slug.into(),
        human_name: human.map(str::to_owned),
        agent_name: agent.into(),
        token_hash: TokenHash([hash; 32]),
        scope: Scope::RepoAdmin,
        expires_at_ms: NOW + 3_600_000,
    }
}

#[tokio::test]
async fn connecting_an_agent_creates_what_is_missing_and_reuses_the_rest() {
    let (_directory, store) = database().await;
    let first = store
        .deployment_connect_agent(&connect("local", None, "agent", 1), NOW)
        .await
        .unwrap();
    assert_eq!(first.actor.kind, IdentityKind::Agent);
    assert_eq!(first.scope, Scope::RepoAdmin);
    let agent = store
        .get_identity(&first.tenant_id, &first.actor.identity_id)
        .await
        .unwrap();
    let owner = store
        .get_identity(&first.tenant_id, agent.owner_id.as_ref().unwrap())
        .await
        .unwrap();
    assert_eq!(
        (owner.kind, owner.name.as_str()),
        (IdentityKind::Human, "Operator")
    );
    let renewed = store
        .deployment_connect_agent(&connect("local", Some("Operator"), "agent", 2), NOW + 1)
        .await
        .unwrap();
    assert_eq!(renewed.actor, first.actor);
    // Renewing does not end the earlier token.
    for hash in [1, 2] {
        store
            .deployment_authenticate(TokenHash([hash; 32]), NOW + 2)
            .await
            .unwrap();
    }
    let second = store
        .deployment_connect_agent(&connect("local", None, "reviewer", 3), NOW + 1)
        .await
        .unwrap();
    assert_eq!(second.tenant_id, first.tenant_id);
    assert_ne!(second.actor, first.actor);
    let elsewhere = store
        .deployment_connect_agent(&connect("other", None, "agent", 4), NOW + 1)
        .await
        .unwrap();
    assert_ne!(elsewhere.tenant_id, first.tenant_id);
    assert_ne!(elsewhere.actor, first.actor);
}

#[tokio::test]
async fn connecting_an_agent_joins_a_bootstrapped_tenant() {
    let (_directory, store) = database().await;
    let root = bootstrap(&*store, "demo", 1).await;
    let connected = store
        .deployment_connect_agent(&connect("demo", None, "agent", 2), NOW + 1)
        .await
        .unwrap();
    assert_eq!(connected.tenant_id, root.tenant_id);
    let agent = store
        .get_identity(&root.tenant_id, &connected.actor.identity_id)
        .await
        .unwrap();
    assert_eq!(agent.owner_id.as_ref(), Some(&root.actor.identity_id));
}

#[tokio::test]
async fn connecting_an_agent_cannot_widen_revive_or_half_create() {
    let (_directory, store) = database().await;
    let root = bootstrap(&*store, "demo", 1).await;
    let mut administrator = connect("demo", None, "agent", 2);
    administrator.scope = Scope::TenantAdmin;
    let mut lasting = connect("fresh", None, "agent", 2);
    lasting.expires_at_ms = NOW + 24 * 3_600_000 + 1;
    for refused in [
        administrator,
        lasting.clone(),
        connect("Not a slug", None, "agent", 2),
        connect("demo", None, " ", 2),
        connect("demo", Some("Nobody"), "agent", 2),
    ] {
        assert_code(
            store.deployment_connect_agent(&refused, NOW).await,
            ErrorCode::InvalidRequest,
        );
    }
    // A token hash that is already in use fails after the inserts, which must
    // not leave a tenant behind: the slug is still free.
    assert_code(
        store
            .deployment_connect_agent(&connect("fresh", None, "agent", 1), NOW)
            .await,
        ErrorCode::Internal,
    );
    bootstrap(&*store, "fresh", 3).await;

    let agent = store
        .deployment_connect_agent(&connect("demo", None, "agent", 4), NOW)
        .await
        .unwrap();
    store
        .disable_identity(&root, &agent.actor.identity_id, NOW + 1)
        .await
        .unwrap();
    assert_code(
        store
            .deployment_connect_agent(&connect("demo", None, "agent", 5), NOW + 2)
            .await,
        ErrorCode::InvalidRequest,
    );
    // The connected agent has no parent token, but its own tokens do.
    let other = store
        .deployment_connect_agent(&connect("demo", None, "other", 6), NOW + 2)
        .await
        .unwrap();
    store
        .mint_token(&other, &mint(&other, 7), NOW + 3)
        .await
        .unwrap();
    store
        .revoke_token(&root, &other.token_id, NOW + 4)
        .await
        .unwrap();
    assert_code(
        store
            .deployment_authenticate(TokenHash([7; 32]), NOW + 5)
            .await,
        ErrorCode::Unauthenticated,
    );
}

#[tokio::test]
async fn disabling_the_owner_ends_a_connected_agent_and_its_tokens() {
    let (_directory, store) = database().await;
    let root = bootstrap(&*store, "demo", 1).await;
    let owner = store
        .create_identity(
            &root,
            &CreateIdentity {
                kind: IdentityKind::Human,
                name: "Second".into(),
                owner_id: None,
            },
            NOW,
        )
        .await
        .unwrap();
    let agent = store
        .deployment_connect_agent(&connect("demo", Some("Second"), "agent", 3), NOW)
        .await
        .unwrap();
    store
        .mint_token(&agent, &mint(&agent, 4), NOW)
        .await
        .unwrap();
    store
        .disable_identity(&root, &owner.id, NOW + 1)
        .await
        .unwrap();
    for hash in [3, 4] {
        assert_code(
            store
                .deployment_authenticate(TokenHash([hash; 32]), NOW + 2)
                .await,
            ErrorCode::Unauthenticated,
        );
    }
}
