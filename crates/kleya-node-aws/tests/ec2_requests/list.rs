use crate::fake::{Answer, FakeEc2};

fn named(names: &[&str]) -> (&'static str, Answer) {
    let one = |(n, name): (usize, &&str)| {
        format!(
            "<item><instanceId>i-0000000{n}</instanceId><instanceState><name>running</name>\
             </instanceState><tagSet><item><key>kleya:managed</key><value>true</value></item>\
             <item><key>Name</key><value>{name}</value></item></tagSet></item>"
        )
    };
    let all: String = names.iter().enumerate().map(one).collect();
    let body =
        format!("<reservationSet><item><instancesSet>{all}</instancesSet></item></reservationSet>");
    ("DescribeInstances", Answer::Reply(body))
}

/// EC2 takes `*` and `?` in a filter for any characters, and `kleya terminate` ends what is found.
#[tokio::test]
async fn a_name_stands_for_itself_and_for_no_pattern() {
    for (asked, found) in [
        ("dev*", &[][..]),
        ("dev?ox", &[]),
        ("devbox", &["devbox"]),
        // Somebody renamed this one in the console.
        ("My Box", &["My Box"]),
    ] {
        let fake = FakeEc2::answering(vec![named(&["devbox", "devfox", "My Box"])]);
        let nodes = fake.provider().list(Some(asked)).await.unwrap();
        let names: Vec<_> = nodes.iter().map(|n| n.name.as_deref().unwrap()).collect();
        assert_eq!(names, found, "{asked}");
        // The request is the one that EC2 always got.
        let call = fake.call("DescribeInstances");
        assert_eq!(call["Filter.2.Name"], "tag:Name");
        assert_eq!(call["Filter.2.Value.1"], asked);
    }
}

#[tokio::test]
async fn a_name_that_the_protocol_cannot_carry_is_left_out_of_a_list() {
    let (most, long) = ("n".repeat(63), "n".repeat(64));
    let fake = FakeEc2::answering(vec![named(&[&most, &long, ""])]);
    let nodes = fake.provider().list(None).await.unwrap();
    let names: Vec<_> = nodes.iter().map(|node| node.name.clone()).collect();
    assert_eq!(names, [Some(most), None, None]);
}
