use ellinden_protocol::{ErrorCode, RequestId};
use ellinden_store::{
    Bootstrap, StoreError, TokenHash, TokenSettings,
    operations::{Claim, Completion, OperationKey},
};
use serde_json::json;

mod common;
use common::TestDatabase;

const NOW: i64 = 1_800_000_000_000;

#[tokio::test]
async fn reservations_survive_restart_and_stale_runs_cannot_overwrite_a_retry() {
    let database = TestDatabase::new().await;
    let store = database.open(TokenSettings::default()).await;
    let principal = store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: "operations".into(),
                human_name: "Operator".into(),
                token_hash: TokenHash([1; 32]),
                expires_at_ms: NOW + 172_800_000,
            },
            NOW,
        )
        .await
        .unwrap();
    let key = OperationKey {
        key: "write-1".into(),
        fingerprint: [7; 32],
    };
    let first = match store.claim_operation(&principal, &key, NOW).await.unwrap() {
        Claim::Run {
            run_id,
            reservation: None,
        } => run_id,
        _ => panic!("expected first claim"),
    };
    assert_eq!(
        store
            .claim_operation(&principal, &key, NOW + 1)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyKeyInUse
    );
    let value = json!({"expected": "0000000000000000000000000000000000000001"});
    store
        .reserve_operation(&principal, &key, &first, &value, NOW + 2)
        .await
        .unwrap();
    let different = OperationKey {
        key: key.key.clone(),
        fingerprint: [8; 32],
    };
    assert_eq!(
        store
            .claim_operation(&principal, &different, NOW + 3)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyKeyReused
    );
    // Even an overdue run is still protected while the process may be writing.
    store
        .deployment_purge_expired_responses(NOW + 86_400_001)
        .await
        .unwrap();
    assert_eq!(
        store
            .claim_operation(&principal, &key, NOW + 86_400_001)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyKeyInUse
    );
    store.close().await;

    let store = database.open(TokenSettings::default()).await;
    store.deployment_recover_operations(NOW + 4).await.unwrap();
    let second = match store
        .claim_operation(&principal, &key, NOW + 5)
        .await
        .unwrap()
    {
        Claim::Run {
            run_id,
            reservation: Some(saved),
        } => {
            assert_eq!(saved, value);
            run_id
        }
        _ => panic!("expected retained reservation"),
    };
    assert_ne!(first, second);
    let completion = Completion {
        status: 200,
        encrypted_response: "opaque-envelope".into(),
    };
    assert_eq!(
        store
            .finish_operation(&principal, &key, &first, Some(&completion), NOW + 6)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyKeyInUse
    );
    assert_eq!(
        store
            .reserve_operation(&principal, &key, &RequestId::new(), &json!({}), NOW + 6)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyKeyInUse
    );
    assert_eq!(database.reservation_counts().await, (1, 1));
    store
        .finish_operation(&principal, &key, &second, Some(&completion), NOW + 7)
        .await
        .unwrap();
    assert_eq!(database.reservation_counts().await, (1, 0));
    match store
        .claim_operation(&principal, &key, NOW + 8)
        .await
        .unwrap()
    {
        Claim::Replay {
            status,
            encrypted_response,
        } => {
            assert_eq!(status, 200);
            assert_eq!(encrypted_response, "opaque-envelope");
        }
        _ => panic!("expected replay"),
    }
    store
        .revoke_token(&principal, &principal.token_id, NOW + 9)
        .await
        .unwrap();
    assert_eq!(
        store
            .claim_operation(&principal, &key, NOW + 10)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::Unauthenticated
    );
    store
        .deployment_purge_expired_responses(NOW + 86_400_001)
        .await
        .unwrap();
    let (remaining, _) = database.response_counts().await;
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn a_key_and_tombstoned_repository_remain_scoped_to_their_tenant() {
    let database = TestDatabase::new().await;
    let store = database.open(TokenSettings::default()).await;
    let mut users = Vec::new();
    for (slug, byte) in [("a", 1), ("b", 2)] {
        users.push(
            store
                .deployment_bootstrap(
                    &Bootstrap {
                        tenant_slug: slug.into(),
                        human_name: "Operator".into(),
                        token_hash: TokenHash([byte; 32]),
                        expires_at_ms: NOW + 86_400_000,
                    },
                    NOW,
                )
                .await
                .unwrap(),
        );
    }
    let key = OperationKey {
        key: "same".into(),
        fingerprint: [1; 32],
    };
    for user in &users {
        assert!(matches!(
            store.claim_operation(user, &key, NOW).await.unwrap(),
            Claim::Run { .. }
        ));
    }
    let repository = store
        .reserve_repository(&users[0], "project", "refs/heads/main", NOW)
        .await
        .unwrap();
    store
        .finish_repository_creation(&users[0].tenant_id, &repository.id, NOW + 1)
        .await
        .unwrap();
    store
        .begin_repository_deletion(&users[0], &repository.id, NOW + 2)
        .await
        .unwrap();
    store
        .finish_repository_deletion(&users[0].tenant_id, &repository.id, NOW + 3)
        .await
        .unwrap();
    assert_eq!(
        store
            .get_repository(&users[0].tenant_id, &repository.id)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::NotFound
    );
    assert_eq!(
        store
            .get_repository_including_deleted(&users[0].tenant_id, &repository.id)
            .await
            .unwrap()
            .state,
        "deleted"
    );
    assert_eq!(
        store
            .get_repository_including_deleted(&users[1].tenant_id, &repository.id)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::NotFound
    );
    assert!(
        store
            .generation_ids(&users[0].tenant_id, &repository.id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn failed_response_cleanup_rolls_back_both_deletions() {
    let database = TestDatabase::new().await;
    let store = database.open(TokenSettings::default()).await;
    let user = store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: "cleanup".into(),
                human_name: "Operator".into(),
                token_hash: TokenHash([1; 32]),
                expires_at_ms: NOW + 172_800_000,
            },
            NOW,
        )
        .await
        .unwrap();
    let key = OperationKey {
        key: "completed".into(),
        fingerprint: [3; 32],
    };
    let Claim::Run { run_id, .. } = store.claim_operation(&user, &key, NOW).await.unwrap() else {
        panic!("expected a fresh reservation");
    };
    store
        .finish_operation(
            &user,
            &key,
            &run_id,
            Some(&Completion {
                status: 200,
                encrypted_response: "opaque-envelope".into(),
            }),
            NOW,
        )
        .await
        .unwrap();
    let repo = store
        .reserve_repository(&user, "project", "refs/heads/main", NOW)
        .await
        .unwrap();
    store
        .finish_repository_creation(&user.tenant_id, &repo.id, NOW)
        .await
        .unwrap();
    let copy = store
        .start_compaction(&user.tenant_id, &repo.id, Some(&user), None, NOW)
        .await
        .unwrap();
    store
        .mint_copy_token(&copy.new_backend_id(), TokenHash([2; 32]), NOW)
        .await
        .unwrap();

    database
        .execute(
            "CREATE TRIGGER interrupt_cleanup BEFORE DELETE ON internal_tokens
             BEGIN SELECT RAISE(ABORT, 'injected storage failure'); END",
            "CREATE FUNCTION interrupt_cleanup() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'injected storage failure'; END; $$;
             CREATE TRIGGER interrupt_cleanup BEFORE DELETE ON internal_tokens
             FOR EACH ROW EXECUTE FUNCTION interrupt_cleanup()",
        )
        .await;
    let deadline = NOW + 86_400_000;
    let failure = store
        .deployment_purge_expired_responses(deadline)
        .await
        .unwrap_err();
    assert!(
        matches!(failure, StoreError::Database(sqlx::Error::Database(ref error))
        if error.message() == "injected storage failure"),
        "{failure:?}"
    );
    assert_eq!(database.response_counts().await, (1, 1));
    database
        .execute(
            "DROP TRIGGER interrupt_cleanup",
            "DROP TRIGGER interrupt_cleanup ON internal_tokens",
        )
        .await;
    store
        .deployment_purge_expired_responses(deadline)
        .await
        .unwrap();
    assert_eq!(database.response_counts().await, (0, 0));
}
