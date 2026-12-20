//! ADR-0026: each generation records its backend instance, keeps it, and a
//! compaction's new generation stays on the instance it compacts.

use ellinden_protocol::{ErrorCode, Principal};
use ellinden_store::{
    Bootstrap, StoreError, TokenHash, TokenSettings, compaction::CompactionStore,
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

fn not_found(result: Result<String, StoreError>) -> bool {
    matches!(result, Err(StoreError::Request(error)) if error.code == ErrorCode::NotFound)
}

#[tokio::test]
async fn generations_keep_their_instance_and_compaction_inherits_it() {
    let database = TestDatabase::new().await;
    let store = database.open(TokenSettings::default()).await;
    let owner = bootstrap(&*store, "owner", 1).await;
    let other = bootstrap(&*store, "other", 2).await;
    let tenant = owner.tenant_id.clone();
    let repository = store
        .reserve_repository(&owner, "project", "main", NOW)
        .await
        .unwrap();
    store
        .finish_repository_creation(&tenant, &repository.id, NOW)
        .await
        .unwrap();

    // Existing and new generations default to the single instance.
    assert_eq!(
        store
            .generation_instance(&tenant, &repository.id, 1)
            .await
            .unwrap(),
        "default"
    );
    assert!(not_found(
        store
            .generation_instance(&other.tenant_id, &repository.id, 1)
            .await
    ));
    assert!(not_found(
        store.generation_instance(&tenant, &repository.id, 2).await
    ));

    // A generation never changes instance, and names follow the instance rule.
    let set = |name: &str| {
        let sql = format!(
            "UPDATE generations SET instance = '{name}' WHERE tenant_id = '{tenant}' AND repository_id = '{}' AND number = 1",
            repository.id
        );
        (sql.clone(), sql)
    };
    let (sqlite, postgres) = set("second");
    let refused = database.try_execute(&sqlite, &postgres).await.unwrap_err();
    assert!(
        refused.contains("a generation keeps its instance"),
        "{refused}"
    );
    // Other updates, and writing the same instance, still pass the trigger.
    let same = format!(
        "UPDATE generations SET instance = instance, updated_at_ms = updated_at_ms + 1 WHERE tenant_id = '{tenant}' AND repository_id = '{}' AND number = 1",
        repository.id
    );
    database.execute(&same, &same).await;

    database
        .execute(
            "DROP TRIGGER generation_instance_is_fixed",
            "ALTER TABLE generations DISABLE TRIGGER generation_instance_is_fixed",
        )
        .await;
    let longest = format!("9-{}", "z".repeat(61));
    for name in [
        "Second",
        "",
        "under_score",
        "-leading",
        "a.b",
        &"a".repeat(64),
    ] {
        let (sqlite, postgres) = set(name);
        let refused = database
            .try_execute(&sqlite, &postgres)
            .await
            .expect_err(&format!("instance name {name:?} was accepted"));
        assert!(
            refused.to_lowercase().contains("check constraint"),
            "{name:?}: {refused}"
        );
    }
    // SQLite's length() stops at NUL, and a BLOB is not a name. Postgres text
    // cannot hold NUL at all.
    if !database.is_postgres() {
        for value in ["'ok' || char(0) || 'evil'", "X'6f6b'"] {
            let sql = format!(
                "UPDATE generations SET instance = {value} WHERE tenant_id = '{tenant}' AND repository_id = '{}' AND number = 1",
                repository.id
            );
            let refused = database
                .try_execute(&sql, &sql)
                .await
                .expect_err(&format!("SQLite accepted {value}"));
            assert!(
                refused.to_lowercase().contains("check constraint"),
                "{value}: {refused}"
            );
        }
    }
    for name in [longest.as_str(), "a", "east-2", "a-", "second"] {
        let (sqlite, postgres) = set(name);
        database.execute(&sqlite, &postgres).await;
    }

    // A compaction copies within one instance.
    store
        .start_compaction(&tenant, &repository.id, Some(&owner), None, NOW + 1)
        .await
        .unwrap();
    assert_eq!(
        store
            .generation_instance(&tenant, &repository.id, 2)
            .await
            .unwrap(),
        "second"
    );

    // A repository can be reserved on a named instance, and the deployment
    // lists the instances that hold a generation that is not deleted.
    let elsewhere = store
        .reserve_repository_on(&owner, "elsewhere", "main", "east-2", NOW + 2)
        .await
        .unwrap();
    assert_eq!(
        store
            .generation_instance(&tenant, &elsewhere.id, 1)
            .await
            .unwrap(),
        "east-2"
    );
    assert!(
        store
            .reserve_repository_on(&owner, "nowhere", "main", "Bad_Name", NOW + 3)
            .await
            .is_err()
    );
    assert_eq!(
        store.deployment_generation_instances().await.unwrap(),
        ["east-2", "second"]
    );
    let retire = format!(
        "UPDATE generations SET state = 'deleted' WHERE tenant_id = '{tenant}' AND repository_id = '{}'",
        elsewhere.id
    );
    database.execute(&retire, &retire).await;
    assert_eq!(
        store.deployment_generation_instances().await.unwrap(),
        ["second"]
    );
    store.close().await;
}
