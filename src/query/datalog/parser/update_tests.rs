#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::parse_datalog_command;
use crate::MinigrafError;

#[test]
fn update_syntax_accept_reject() {
    for input in [
        "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work 10 :max-writes 2])",
        "(update [:max-writes 0 :retract [[?e ?a ?v]] :max-work 0 :where [?e ?a ?v]])",
        "(update [:where [$e :a ?v] [(ref? ?v)] :assert [[$e $a ?v]] :retract [] :max-work $w :max-writes $d :valid-from $from :valid-to $to :valid-at $at :query-memory-limit $m :max-derived-facts $f :max-iterations $i])",
        "(update [:where [?e :a ?v] (not [?e :bad true]) (not-join [?e] [?e :bad ?b]) (or [?e :x 1] [?e :x 2]) (or-join [?e] [?e :x 1] [?e :x 2]) (reachable ?e ?v) [(collect-set ?e :tags) ?s] :assert [[?e :tags ?s]] :max-work 9223372036854775807 :max-writes 9223372036854775807 :any-valid-time])",
        "(update [:where [(= 1 1)] :assert [[:e :a #{1 :k}]] :max-work 1 :max-writes 1 :valid-from \"2024-01-01T00:00:00Z\" :valid-to \"2025-01-01T00:00:00Z\"])",
    ] {
        parse_datalog_command(input).expect(input);
    }
}

#[test]
fn update_syntax_errors() {
    for input in [
        "(update)",
        "(update [])",
        "(update {})",
        "(update [] [])",
        "(update [:where [?e :a ?v] :max-work 1 :max-writes 1])",
        "(update [:assert [[:e :a 1]] :max-work 1 :max-writes 1])",
        "(update [:where :assert [[:e :a 1]] :max-work 1 :max-writes 1])",
        "(update [:where [?e :a ?v] :assert [] :retract [] :max-work 1 :max-writes 1])",
        "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work 1])",
        "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-writes 1])",
        "(update [:where [?e :a ?v] :assert [[?e :b]] :max-work 1 :max-writes 1])",
        "(update [:where [?e :a ?v] :assert [[?e :b ?v {}]] :max-work 1 :max-writes 1])",
        "(update [:where [?e :a ?v] :assert [[?e :b ?missing]] :max-work 1 :max-writes 1])",
        "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :assert [] :max-work 1 :max-writes 1])",
        "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work 1 :max-work 2 :max-writes 1])",
        "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work 1 :max-writes 1 :valid-from :any-valid-time])",
    ] {
        let error = MinigrafError::from(parse_datalog_command(input).expect_err(input));
        assert!(
            error.code().starts_with("PRS-"),
            "{}: {}",
            input,
            error.code()
        );
    }
    for section in [
        ":find ?e",
        ":with ?e",
        ":as-of 1",
        ":limit 1",
        ":offset 1",
        ":order-by [?e]",
        ":distinct",
        ":max-results 1",
    ] {
        let input = format!(
            "(update [:where [?e :a ?v] :assert [[?e :b ?v]] :max-work 1 :max-writes 1 {section}])"
        );
        let error = MinigrafError::from(parse_datalog_command(&input).expect_err(section));
        assert!(error.code().starts_with("PRS-"));
    }
    for cap in [":max-work", ":max-writes"] {
        let other = if cap == ":max-work" {
            ":max-writes"
        } else {
            ":max-work"
        };
        for value in ["-1", "1.5", "true", "\"1\""] {
            let input = format!(
                "(update [:where [?e :a ?v] :assert [[?e :b ?v]] {cap} {value} {other} 1])"
            );
            assert_eq!(
                MinigrafError::from(parse_datalog_command(&input).expect_err(&input)).code(),
                "PRS-115"
            );
        }
    }
}

#[test]
fn update_executor_rejects_parsed_command() {
    use crate::graph::storage::FactStorage;
    use crate::query::datalog::executor::DatalogExecutor;
    let executor = DatalogExecutor::new(FactStorage::new());
    let cmd = parse_datalog_command(
        "(update [:where [?e :a ?v] :retract [[?e :a ?v]] :max-work 10 :max-writes 2])",
    )
    .unwrap();
    assert_eq!(
        MinigrafError::from(executor.execute(cmd.clone()).unwrap_err()).code(),
        "API-028"
    );
    assert_eq!(
        MinigrafError::from(executor.open(cmd).err().unwrap()).code(),
        "API-028"
    );
}
