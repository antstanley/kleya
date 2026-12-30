//! The commands that messages propose, which have to see what the command of the caller saw.

use crate::bench::{finish, Bench};
use kleya_core::util::shell_word;

#[tokio::test(flavor = "multi_thread")]
async fn a_proposed_command_has_the_options_of_the_caller() {
    let bench = Bench::new().await;
    let machine = &bench.machine;
    let config = shell_word(&machine.path("config.toml").to_string_lossy());
    let given = ["--profile", "my lab", "--region", "eu-west-1"];
    let options = format!("--config {config} --profile 'my lab' --region eu-west-1");
    for (args, way_on) in [
        (
            &["space", "exec", "alpha", "--ws", "main", "--", "true"][..],
            format!("run: kleya {options} space mount alpha --ws main"),
        ),
        // What the owner has to run on another machine cannot use the options of this one.
        (
            &["space", "exec", "beta", "--ws", "main", "--", "true"],
            "machine of its owner: kleya space attach beta --node <NODE> --ws main".into(),
        ),
        (
            &["creds", "store", "docs"],
            format!("for example: kleya {options} creds store docs --variable DOCS_TOKEN"),
        ),
        (
            &["creds", "approve", "--end"],
            format!("can still use it: kleya {options} creds status names them"),
        ),
    ] {
        let mut command = machine.kleya(&given);
        let code = if args.contains(&"--end") { 0 } else { 2 };
        let out = finish(command.args(args).spawn().unwrap())
            .await
            .exits(code);
        assert!(out.printed.contains(&way_on), "{args:?}: {out:#?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proposed_command_has_no_option_that_is_not_needed() {
    let bench = Bench::new().await;
    let machine = &bench.machine;
    let usual = machine.kleya(&[]);
    let envs = usual.as_std().get_envs();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_kleya"));
    command
        .envs(envs.filter_map(|(name, value)| Some((name, value?))))
        .env_remove("KLEYA_CONFIG")
        .env_remove("KLEYA_PROFILE")
        .env_remove("KLEYA_REGION")
        .args(["space", "exec", "alpha", "--ws", "main", "--", "true"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let out = finish(command.spawn().unwrap()).await.exits(2);
    let way_on = "run: kleya space mount alpha";
    assert!(out.printed.contains(way_on), "{out:#?}");
}
