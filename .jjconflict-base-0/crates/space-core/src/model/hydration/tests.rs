//! Labels, selectors, rules and their order.

use super::*;

fn site(label: &str) -> SiteLabel {
    SiteLabel::new(label).unwrap()
}

fn endpoint(byte: u8) -> IrohEndpointId {
    IrohEndpointId::from_bytes([byte; 32])
}

fn reader(label: Option<&str>) -> ReaderIdentity {
    ReaderIdentity {
        endpoint: endpoint(1),
        site: label.map(site),
    }
}

fn rule(reader: &str, source: &str, strategy: HydrationStrategy) -> HydrationRule {
    HydrationRule {
        reader: reader.parse().unwrap(),
        source: source.parse().unwrap(),
        strategy,
        max_concurrency: None,
    }
}

fn policy(rules: Vec<HydrationRule>) -> HydrationPolicy {
    HydrationPolicy {
        local_site: None,
        rules,
    }
}

#[test]
fn a_site_label_has_the_syntax_of_a_space_name_and_is_not_s3() {
    for (len, accepted) in [
        (0, false),
        (1, true),
        (SITE_LABEL_BYTES_MAX - 1, true),
        (SITE_LABEL_BYTES_MAX, true),
        (SITE_LABEL_BYTES_MAX + 1, false),
    ] {
        assert_eq!(SiteLabel::new("a".repeat(len)).is_ok(), accepted, "{len}");
    }
    for good in ["home", "aws-eu-west-1", "0", "s3-", "s33", "9-"] {
        assert_eq!(site(good).to_string(), good);
        assert_eq!(good.parse::<SiteLabel>().unwrap().as_str(), good);
    }
    for bad in ["s3", "-home", "Home", "ho me", "home_1", "höme", "*", "a.b"] {
        assert!(SiteLabel::new(bad).is_err(), "{bad}");
        assert!(serde_json::from_value::<SiteLabel>(bad.into()).is_err());
    }
}

#[test]
fn selectors_are_read_and_written_as_text() {
    let id = endpoint(7).to_hex();
    let longest = "a".repeat(SITE_LABEL_BYTES_MAX);
    for text in ["*", "home", longest.as_str(), id.as_str()] {
        let selector: HydrationReader = serde_json::from_value(text.into()).unwrap();
        assert_eq!(serde_json::to_value(&selector).unwrap(), text);
        let selector: HydrationSource = serde_json::from_value(text.into()).unwrap();
        assert_eq!(serde_json::to_value(&selector).unwrap(), text);
    }
    assert_eq!(
        "s3".parse::<HydrationSource>().unwrap(),
        HydrationSource::S3
    );
    assert!("s3".parse::<HydrationReader>().is_err());
    let upper = id.to_uppercase().replace("07", "0A");
    for bad in ["", "**", "a*", upper.as_str(), &id[1..63].replace('7', "_")] {
        assert!(bad.parse::<HydrationReader>().is_err(), "{bad}");
        assert!(bad.parse::<HydrationSource>().is_err(), "{bad}");
    }
    for text in ["s3", id.as_str()] {
        let source: ChunkSourceId = serde_json::from_value(text.into()).unwrap();
        assert_eq!(serde_json::to_value(source).unwrap(), text);
    }
    assert!("home".parse::<ChunkSourceId>().is_err());
    assert!(ChunkSourceId::Peer(endpoint(255)) < ChunkSourceId::S3);
}

#[test]
fn a_strategy_is_shown_as_it_is_written_in_a_rule() {
    use HydrationStrategy::{Adaptive, Fallback, Never, Prefer};
    for strategy in [Prefer, Adaptive, Fallback, Never] {
        let written = serde_json::to_value(strategy).unwrap();
        assert_eq!(written, strategy.to_string());
    }
    assert_eq!(Fallback.to_string(), "fallback");
}

#[test]
fn the_first_rule_that_matches_both_ends_applies() {
    use HydrationStrategy::{Adaptive, Fallback, Never, Prefer};
    let rules = policy(vec![
        rule("aws", "s3", Prefer),
        rule("aws", "home", Fallback),
        rule("home", "home", Prefer),
        rule(&endpoint(1).to_hex(), &endpoint(2).to_hex(), Never),
        rule("lab", "*", Never),
    ]);
    let peer = ChunkSourceId::Peer(endpoint(2));
    let other = ChunkSourceId::Peer(endpoint(3));
    let home = site("home");
    for (from, source, label, expected) in [
        (Some("aws"), ChunkSourceId::S3, None, Prefer),
        (Some("aws"), other, Some(&home), Fallback),
        // The endpoint rule comes later than the one for the site.
        (Some("aws"), peer, Some(&home), Fallback),
        (Some("aws"), peer, None, Never),
        (Some("aws"), other, None, Adaptive),
        (Some("home"), ChunkSourceId::S3, None, Adaptive),
        (Some("home"), other, Some(&home), Prefer),
        (None, other, Some(&home), Adaptive),
        (None, peer, Some(&home), Never),
        (Some("lab"), ChunkSourceId::S3, None, Never),
        (Some("lab"), other, None, Never),
    ] {
        let used = rules.use_of(&reader(from), &source, label);
        assert_eq!(used.strategy, expected, "{from:?} {source} {label:?}");
        assert_eq!(used.max_concurrency, HYDRATION_SOURCE_CONCURRENCY_DEFAULT);
    }
    let none = HydrationPolicy::default();
    let used = none.use_of(&reader(None), &other, None);
    assert_eq!(used, SourceUse::default());
}

#[test]
fn an_unlabelled_member_matches_only_everything_and_its_endpoint() {
    let anyone = HydrationReader::Any;
    let me = HydrationReader::Endpoint(endpoint(1));
    let home = HydrationReader::Site(site("home"));
    assert!(anyone.matches(&endpoint(1), None));
    assert!(me.matches(&endpoint(1), None));
    assert!(!me.matches(&endpoint(2), None));
    assert!(!home.matches(&endpoint(1), None));
    assert!(!home.matches(&endpoint(1), Some(&site("work"))));
    assert!(home.matches(&endpoint(1), Some(&site("home"))));
    // S3 is no member of a site, and a member is not S3.
    assert!(!HydrationSource::Member(home).matches(&ChunkSourceId::S3, None));
    assert!(!HydrationSource::S3.matches(&ChunkSourceId::Peer(endpoint(1)), None));
    assert!(HydrationSource::Member(anyone).matches(&ChunkSourceId::S3, None));
}

#[test]
fn the_number_of_rules_and_their_concurrency_are_bounded() {
    let any = || rule("*", "*", HydrationStrategy::Adaptive);
    for (count, accepted) in [
        (HYDRATION_RULES_MAX - 1, true),
        (HYDRATION_RULES_MAX, true),
        (HYDRATION_RULES_MAX + 1, false),
    ] {
        let rules = policy(vec![any(); count]);
        assert_eq!(rules.validate().is_ok(), accepted, "{count}");
    }
    let max = HYDRATION_SOURCE_CONCURRENCY_MAX;
    for (limit, accepted) in [
        (0, false),
        (1, true),
        (2, true),
        (max - 1, true),
        (max, true),
        (max + 1, false),
    ] {
        let mut limited = any();
        limited.max_concurrency = Some(limit);
        let rules = policy(vec![any(), limited.clone()]);
        assert_eq!(rules.validate().is_ok(), accepted, "{limit}");
        if accepted {
            let used = policy(vec![limited]).use_of(&reader(None), &ChunkSourceId::S3, None);
            assert_eq!(used.max_concurrency, limit);
        }
    }
    let mut never = rule("*", "s3", HydrationStrategy::Never);
    assert!(policy(vec![never.clone()]).validate().is_ok());
    never.max_concurrency = Some(16);
    assert!(policy(vec![never]).validate().is_err());
}

#[test]
fn a_policy_is_read_from_the_documented_json() {
    let text = r#"{
        "local_site": "home",
        "rules": [
            { "reader": "aws-eu-west-1", "source": "s3", "strategy": "prefer",
              "max_concurrency": 32 },
            { "reader": "aws-eu-west-1", "source": "home", "strategy": "fallback" },
            { "reader": "home", "source": "home", "strategy": "prefer" }
        ]
    }"#;
    let read: HydrationPolicy = serde_json::from_str(text).unwrap();
    read.validate().unwrap();
    let written = serde_json::to_value(&read).unwrap();
    assert_eq!(
        written,
        serde_json::from_str::<serde_json::Value>(text).unwrap()
    );
    let empty: HydrationPolicy = serde_json::from_str("{}").unwrap();
    assert_eq!(empty, HydrationPolicy::default());
    assert_eq!(serde_json::to_string(&empty).unwrap(), r#"{"rules":[]}"#);
    for bad in [
        r#"{ "site": "home" }"#,
        r#"{ "rules": [{ "reader": "*", "source": "*" }] }"#,
        r#"{ "rules": [{ "reader": "*", "source": "*", "strategy": "race" }] }"#,
        r#"{ "rules": [{ "reader": "s3", "source": "*", "strategy": "never" }] }"#,
        r#"{ "rules": [{ "reader": "*", "source": "*", "strategy": "never", "x": 1 }] }"#,
        r#"{ "local_site": "s3" }"#,
    ] {
        assert!(
            serde_json::from_str::<HydrationPolicy>(bad).is_err(),
            "{bad}"
        );
    }
}
