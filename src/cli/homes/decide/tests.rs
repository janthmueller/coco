use super::*;
use crate::cli::homes::config::Config;

fn homes() -> Vec<Home> {
    Config::parse("[homes.lab]\nssh = 'lab'\n[homes.other]\nssh = 'other'\n")
        .unwrap()
        .inventory_homes()
}

fn found(decision_id: Uuid, state: DecisionState) -> Option<HomeDecisionLookup> {
    Some(HomeDecisionLookup::Found { decision_id, state })
}

#[test]
fn only_one_pending_match_and_complete_coverage_can_be_answered() {
    let homes = homes();
    let decision_id = Uuid::new_v4();
    let absent = Some(HomeDecisionLookup::Missing { decision_id });
    let pending = found(decision_id, DecisionState::Pending);
    assert_eq!(
        owner(&homes, &[absent, pending], decision_id)
            .unwrap()
            .name(),
        "other"
    );
    for (replies, expected) in [
        ([absent, absent], "not found on any configured home"),
        ([pending, None], "could not check workspace homes: other"),
        ([pending, pending], "matches multiple homes: lab, other"),
        (
            [pending, found(Uuid::new_v4(), DecisionState::Pending)],
            "could not check workspace homes: other",
        ),
    ] {
        let error = owner(&homes, &replies, decision_id).err().unwrap();
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[test]
fn remembered_nonpending_decisions_report_their_state_and_are_not_routed() {
    let homes = homes();
    let decision_id = Uuid::new_v4();
    for state in [
        DecisionState::Submitted,
        DecisionState::Resolved,
        DecisionState::Orphaned,
    ] {
        let replies = [
            Some(HomeDecisionLookup::Missing { decision_id }),
            found(decision_id, state),
        ];
        let error = owner(&homes, &replies, decision_id).err().unwrap();
        assert!(
            error
                .to_string()
                .contains(&format!("is {} on other", state.as_str()))
        );
    }
}
