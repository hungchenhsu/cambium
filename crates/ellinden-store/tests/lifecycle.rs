//! Branch lifecycle and compaction bookkeeping at the store boundary, so every
//! store implementation runs the statements that order by insertion.

use ellinden_protocol::{BranchId, ErrorCode, ObjectId, Principal};
use ellinden_store::{
    Bootstrap, RepositoryRecord, TokenHash, TokenSettings, compaction::CompactionStore,
    lifecycle::BranchCreation,
};

mod common;
use common::TestDatabase;

const NOW: i64 = 1_800_000_000_000;

async fn bootstrap(store: &dyn CompactionStore, tenant: &str, hash: u8) -> Principal {
    store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: tenant.into(),
                human_name: "Operator".into(),
                token_hash: TokenHash([hash; 32]),
                expires_at_ms: NOW + 86_400_000,
            },
            NOW,
        )
        .await
        .unwrap()
}

async fn ready_repository(
    store: &dyn CompactionStore,
    principal: &Principal,
    name: &str,
) -> RepositoryRecord {
    let repository = store
        .reserve_repository(principal, name, "main", NOW)
        .await
        .unwrap();
    store
        .finish_repository_creation(&principal.tenant_id, &repository.id, NOW)
        .await
        .unwrap();
    repository
}

#[tokio::test]
async fn active_branch_names_are_scoped_to_the_tenant_and_repository() {
    let database = TestDatabase::new().await;
    let store = database.open(TokenSettings::default()).await;
    let first = bootstrap(&*store, "first", 1).await;
    let second = bootstrap(&*store, "second", 2).await;

    for (owner, name, scope) in [
        (&first, "project", "first tenant"),
        (&second, "project", "second tenant"),
        (&first, "another", "second repository in the first tenant"),
    ] {
        let repo = ready_repository(&*store, owner, name).await;
        let mut branch = BranchCreation {
            id: BranchId::new(),
            backup_of: None,
            backup_owner_id: None,
            repository_id: repo.id,
            name: "refs/heads/shared".into(),
            start_commit: "a".repeat(40).parse().unwrap(),
            expires_at_ms: NOW + 1_000,
        };
        let saved = store
            .reserve_branch(owner, &branch, NOW)
            .await
            .unwrap_or_else(|error| panic!("first reservation in {scope}: {error:?}"));
        assert_eq!(saved.tenant_id, owner.tenant_id);
        assert_eq!(saved.repository_id, branch.repository_id);
        assert_eq!(saved.name, branch.name);

        branch.id = BranchId::new();
        assert_eq!(
            store
                .reserve_branch(owner, &branch, NOW)
                .await
                .unwrap_err()
                .code(),
            ErrorCode::AlreadyExists,
            "duplicate reservation in {scope}"
        );
    }
}

#[tokio::test]
async fn long_branch_names_are_unique_by_their_full_value() {
    let database = TestDatabase::new().await;
    let store = database.open(TokenSettings::default()).await;
    let principal = bootstrap(&*store, "lifecycle", 1).await;
    let repository = ready_repository(&*store, &principal, "project").await;

    // Distinct three-byte sequences prevent compression from hiding the old
    // Postgres B-tree tuple limit. The two refs differ only in the last byte.
    let mut name = String::from("refs/heads/");
    for i in 0..1320 {
        name.push(char::from(b'a' + (i / 121) as u8));
        name.push(char::from(b'A' + (i / 11 % 11) as u8));
        name.push(char::from(b"0123456789_"[i % 11]));
    }
    let branch = BranchCreation {
        id: BranchId::new(),
        backup_of: None,
        backup_owner_id: None,
        repository_id: repository.id,
        name,
        start_commit: "a".repeat(40).parse().unwrap(),
        expires_at_ms: NOW + 1_000,
    };
    let saved = store
        .reserve_branch(&principal, &branch, NOW)
        .await
        .unwrap();
    assert_eq!(saved.name, branch.name);

    let mut other = BranchCreation {
        id: BranchId::new(),
        ..branch.clone()
    };
    assert_eq!(
        store
            .reserve_branch(&principal, &other, NOW)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::AlreadyExists
    );
    other.name.pop();
    other.name.push('-');
    let saved = store.reserve_branch(&principal, &other, NOW).await.unwrap();
    assert_eq!(saved.name, other.name);
    assert_ne!(saved.id, branch.id);
}

#[tokio::test]
async fn expiry_name_reuse_and_compaction_follow_insertion_order() {
    let database = TestDatabase::new().await;
    let store = database.open(TokenSettings::default()).await;
    let principal = bootstrap(&*store, "lifecycle", 1).await;
    let repository = ready_repository(&*store, &principal, "project").await;
    let tenant = principal.tenant_id.clone();
    let start: ObjectId = "a".repeat(40).parse().unwrap();
    let branch = |expires_at_ms| BranchCreation {
        id: BranchId::new(),
        backup_of: None,
        backup_owner_id: None,
        repository_id: repository.id.clone(),
        name: "scratch".into(),
        start_commit: start.clone(),
        expires_at_ms,
    };

    let first = store
        .reserve_branch(&principal, &branch(NOW + 1_000), NOW)
        .await
        .unwrap();
    assert_eq!(
        store
            .blocked_branch_names(&tenant, &repository.id, NOW)
            .await
            .unwrap(),
        ["scratch"],
        "a branch being created blocks its name"
    );
    store
        .finish_branch_creation(&tenant, &first.id, true, NOW)
        .await
        .unwrap();
    assert!(
        store
            .blocked_branch_names(&tenant, &repository.id, NOW)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .list_branches(&tenant, &repository.id, None, 10)
            .await
            .unwrap()
            .len(),
        1
    );

    // Past its deadline, the branch is pending and blocked.
    let pending = store
        .pending_branches(&tenant, &repository.id, NOW + 1_000)
        .await
        .unwrap();
    assert_eq!(
        pending.iter().map(|b| &b.id).collect::<Vec<_>>(),
        [&first.id]
    );
    store
        .begin_branch_expiry(&tenant, &first.id, NOW + 1_001)
        .await
        .unwrap();
    store
        .finish_branch_expiry(&tenant, &first.id, NOW + 1_002)
        .await
        .unwrap();
    assert_eq!(
        store
            .expired_branch_names(&tenant, &repository.id)
            .await
            .unwrap(),
        ["scratch"]
    );
    assert_eq!(
        store
            .blocked_branch_names(&tenant, &repository.id, NOW + 1_003)
            .await
            .unwrap(),
        ["scratch"],
        "an unreclaimed expiry blocks its name"
    );

    // A newer live branch with the same name unblocks it.
    let second = store
        .reserve_branch(&principal, &branch(NOW + 5_000), NOW + 1_004)
        .await
        .unwrap();
    store
        .finish_branch_creation(&tenant, &second.id, true, NOW + 1_004)
        .await
        .unwrap();
    assert!(
        store
            .blocked_branch_names(&tenant, &repository.id, NOW + 1_005)
            .await
            .unwrap()
            .is_empty(),
        "the newer live branch owns the name"
    );
    assert_eq!(
        store
            .pending_branches(&tenant, &repository.id, NOW + 5_000)
            .await
            .unwrap()
            .iter()
            .map(|b| &b.id)
            .collect::<Vec<_>>(),
        [&second.id]
    );

    // Compactions: the latest is the most recently started one.
    assert!(
        store
            .latest_compaction(&tenant, &repository.id)
            .await
            .unwrap()
            .is_none()
    );
    let compaction = store
        .start_compaction(&tenant, &repository.id, Some(&principal), None, NOW + 1_006)
        .await
        .unwrap();
    assert_eq!(
        store
            .latest_compaction(&tenant, &repository.id)
            .await
            .unwrap()
            .map(|c| c.id),
        Some(compaction.id.clone())
    );
    let fenced = store
        .fence_compaction(&compaction, NOW + 1_007)
        .await
        .unwrap();
    assert_eq!(fenced.stage, "catching_up");
    assert_eq!(
        fenced.state["excluded_names"],
        serde_json::json!([]),
        "the reused name belongs to the live branch"
    );
    assert_eq!(fenced.state["expiry_ids"], serde_json::json!([first.id]));
}

#[tokio::test]
async fn backups_are_scoped_counted_and_expire_with_their_owner() {
    let database = TestDatabase::new().await;
    let store = database.open(TokenSettings::default()).await;
    let owner = bootstrap(&*store, "first", 1).await;
    let other = bootstrap(&*store, "second", 2).await;
    let repo = ready_repository(&*store, &owner, "project").await.id;
    let another = ready_repository(&*store, &owner, "another").await.id;
    let tenant = &owner.tenant_id;
    let me = &owner.actor.identity_id;
    let original = format!("refs/heads/{}", "work".repeat(900));
    let id = BranchId::new();
    let creation = BranchCreation {
        name: format!("refs/ellinden-backup/{id}"),
        id,
        repository_id: repo.clone(),
        backup_of: Some(original.clone()),
        backup_owner_id: Some(BranchId::new()),
        start_commit: "a".repeat(40).parse().unwrap(),
        expires_at_ms: NOW + 1000,
    };
    let saved = store.reserve_branch(&owner, &creation, NOW).await.unwrap();
    assert_eq!(saved.backup_of, creation.backup_of);
    assert_eq!(saved.backup_owner_id, creation.backup_owner_id);
    assert!(
        store
            .live_backups(tenant, &repo, &original, None, NOW)
            .await
            .unwrap()
            .is_empty()
    );
    let next_id = BranchId::new();
    let retry = BranchCreation {
        name: format!("refs/ellinden-backup/{next_id}"),
        id: next_id,
        ..creation.clone()
    };
    assert_eq!(
        store
            .reserve_branch(&owner, &retry, NOW)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::RepositoryBusy
    );
    let present = [saved.name.clone()].into_iter().collect();
    assert_eq!(
        store
            .live_backup_count(tenant, &repo, me, &Default::default(), NOW)
            .await
            .unwrap(),
        (1, 1)
    );
    store
        .finish_branch_creation(tenant, &saved.id, true, NOW)
        .await
        .unwrap();
    let found = store
        .live_backups(tenant, &repo, &original, Some(&saved.start_commit), NOW)
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, saved.id);
    assert_eq!(
        store
            .branch_owner(tenant, &repo, &saved.name)
            .await
            .unwrap()
            .unwrap()
            .id,
        saved.id
    );
    assert_eq!(
        store
            .live_backup_count(tenant, &repo, me, &present, NOW)
            .await
            .unwrap(),
        (1, 1)
    );
    assert_eq!(
        store
            .live_backup_count(tenant, &repo, me, &Default::default(), NOW)
            .await
            .unwrap(),
        (0, 0)
    );
    for (t, r, now) in [
        (tenant, &another, NOW),
        (&other.tenant_id, &repo, NOW),
        (tenant, &repo, NOW + 1000),
    ] {
        assert!(
            store
                .live_backups(t, r, &original, None, now)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .live_backup_count(t, r, me, &present, now)
                .await
                .unwrap(),
            (0, 0)
        );
    }
    assert_eq!(
        store
            .live_backup_count(tenant, &repo, &other.actor.identity_id, &present, NOW)
            .await
            .unwrap(),
        (1, 0)
    );
    store.release_backup(tenant, &saved.id, NOW).await.unwrap();
    for (commit, count) in [(None, 1), (Some(&saved.start_commit), 0)] {
        let found = store
            .live_backups(tenant, &repo, &original, commit, NOW)
            .await
            .unwrap();
        assert_eq!(found.len(), count);
    }
    let different = "b".repeat(40).parse().unwrap();
    assert!(
        store
            .live_backups(tenant, &repo, &original, Some(&different), NOW)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .live_backups(tenant, &repo, "refs/heads/other", None, NOW)
            .await
            .unwrap()
            .is_empty()
    );
    for deadline in [None, Some(NOW + 2000)] {
        assert_eq!(
            store
                .change_branch(&owner, &repo, &saved.id, deadline, NOW)
                .await
                .unwrap_err()
                .code(),
            ErrorCode::InvalidRequest
        );
    }
    let compaction = store
        .start_compaction(tenant, &repo, Some(&owner), None, NOW)
        .await
        .unwrap();
    let fenced = store.fence_compaction(&compaction, NOW).await.unwrap();
    assert_eq!(
        fenced.state["branch_owners"][&saved.name],
        serde_json::json!(saved.id)
    );
    assert_eq!(
        store
            .reserve_branch(&owner, &creation, NOW)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::RepositoryBusy
    );
}
