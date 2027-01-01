//! Admission counts and optional capacity through the existing private owner.

use crate::app::model_request_budget::{DEFAULT_MODEL_REQUEST_LIMIT, ModelRequestBudget};
use crate::domain::context::ProviderSessionRole;

#[test]
fn unlimited_budget_counts_primary_and_vision_without_a_finite_replacement_cap() {
    assert_eq!(DEFAULT_MODEL_REQUEST_LIMIT, 0);
    let budget = ModelRequestBudget::new(DEFAULT_MODEL_REQUEST_LIMIT);
    assert_eq!(budget.limit(), None);
    for index in 0..10_005 {
        let role = if index % 2 == 0 {
            ProviderSessionRole::Primary
        } else {
            ProviderSessionRole::Vision
        };
        assert_eq!(budget.admit(role), Ok(()));
    }
    assert_eq!(budget.remaining(), None);
    assert_eq!(budget.counts().primary, 5_003);
    assert_eq!(budget.counts().vision, 5_002);
    assert_eq!(budget.counts().total(), 10_005);
}

#[test]
fn handoff_retry_preserves_remaining_nodes_and_the_next_primary_admission() {
    let budget = ModelRequestBudget::new(4);
    let primary = ProviderSessionRole::Primary;
    budget.admit(ProviderSessionRole::Vision).unwrap();
    budget.admit_reserving(primary, 2).unwrap();
    assert_eq!(budget.admit_reserving(primary, 2), Err(4));
    budget.admit_reserving(primary, 1).unwrap();
    assert_eq!(budget.admit_reserving(primary, 1), Err(4));
    budget.admit(primary).unwrap();
    assert_eq!(budget.counts().total(), 4);
}

#[test]
fn positive_budgets_keep_exact_shared_exhaustion_and_counts() {
    for limit in [1, 32, 10_000] {
        let budget = ModelRequestBudget::new(limit);
        assert_eq!(budget.limit(), Some(limit));
        assert_eq!(budget.remaining(), Some(limit));
        for index in 0..limit {
            let role = if index % 2 == 0 {
                ProviderSessionRole::Primary
            } else {
                ProviderSessionRole::Vision
            };
            assert_eq!(budget.admit(role), Ok(()));
            assert_eq!(budget.remaining(), Some(limit - index - 1));
        }
        for role in [ProviderSessionRole::Primary, ProviderSessionRole::Vision] {
            assert_eq!(budget.admit(role), Err(limit));
        }
        assert_eq!(budget.counts().total(), limit);
        assert_eq!(budget.remaining(), Some(0));
    }
}
