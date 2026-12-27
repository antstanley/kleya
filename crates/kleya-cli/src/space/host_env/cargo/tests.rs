use super::*;

fn is_doubtful(text: &str) -> bool {
    Script::of(text).is_doubtful()
}

#[test]
fn a_build_script_that_builds_with_cargo_is_recognized() {
    for script in [
        r#"Command::new(env!("CARGO")).args(["build", "--target-dir", out])"#,
        r#"Command::new(env::var_os("CARGO").unwrap()).arg("rustc")"#,
        r#"Command::new("cargo").arg("+nightly").env("CARGO_TARGET_DIR", out)"#,
        r#"Command::new("rustc").arg("-V"); Command::new("cargo").args(["rustc", "--lib"])"#,
    ] {
        assert!(is_doubtful(script), "{script}");
    }
    for word in BUILDS {
        for program in PROGRAMS {
            let script = format!("Command::new({program}).arg({word})");
            assert!(is_doubtful(&script), "{script}");
            let script = format!("{script}.env_remove(\"CARGO_BUILD_BUILD_DIR\")");
            assert!(!is_doubtful(&script), "{script}");
        }
        assert!(!is_doubtful(&format!("Command::new({word})")));
    }
    for script in [
        "",
        r#"fn main() { println!("cargo:rerun-if-changed=build.rs"); }"#,
        r#"Command::new(env!("CARGO")).args(["metadata", "--no-deps"])"#,
        r#"Command::new("make").arg("build")"#,
        r#"env::var("CARGO_PKG_VERSION"); cc::Build::new().file("a.c")"#,
        // Many scripts ask both programs only for their version.
        r#"for mut one in [Command::new("cargo"), Command::new( "rustc")] { one.arg("-V"); }"#,
        r#"env::var("RUSTC").unwrap_or("rustc".into()); Command::new("cargo").arg("-V")"#,
        r#"var_os("RUSTDOC").unwrap_or_else(|| "rustdoc".into()); Command::new("cargo")"#,
        r#"var("RUSTC").unwrap_or(String::from("rustc")); Command::new("cargo")"#,
    ] {
        assert!(!is_doubtful(script), "{script}");
    }
}

#[test]
fn a_manifest_names_its_build_scripts_as_cargo_reads_them() {
    let scripts = |text: &str| Manifest::of(text).scripts;
    for usual in [
        "",
        "[package]\nname = 'a'",
        "[package]\nbuild = true",
        // Cargo refuses these, so nothing is built with them.
        "[package]\nbuild = 1",
        "[package]\nname = {{name}}",
        // Only the package can name one.
        "build = 'a.rs'\n[workspace.package]\nbuild = 'a.rs'",
    ] {
        assert_eq!(scripts(usual), ["build.rs"], "{usual}");
    }
    let none: [&str; 0] = [];
    assert_eq!(scripts("[package]\nbuild = false"), none);
    assert_eq!(scripts("[package]\nbuild = []"), none);
    assert_eq!(scripts("[package]\nbuild = 'x/a.rs'"), ["x/a.rs"]);
    assert_eq!(scripts("[project]\nbuild = 'a.rs'"), ["a.rs"]);
    let list = "[package]\nbuild = ['a.rs', '../b.rs']";
    assert_eq!(scripts(list), ["a.rs", "../b.rs"]);
}

#[test]
fn a_crate_that_builds_with_cargo_is_found_wherever_build_dependencies_can_be() {
    let builder = |text: &str| Manifest::of(text).builder(&[]).map(str::to_owned);
    for name in BUILDERS {
        let text = format!("[build-dependencies]\n{name} = '1'");
        assert_eq!(builder(&text).as_deref(), Some(name));
    }
    for text in [
        "[build-dependencies.escargot]\nversion = '1'",
        "[build_dependencies]\nescargot = '1'",
        "[build-dependencies]\nhelper = {package = 'escargot', version = '1'}",
        "[target.'cfg(unix)'.build-dependencies]\nescargot = '1'",
        "[target.x86_64-unknown-linux-gnu.build_dependencies]\nescargot = '1'",
        "[build-dependencies]\nescargot.workspace = true",
    ] {
        assert_eq!(builder(text).as_deref(), Some("escargot"), "{text}");
    }
    for text in [
        "",
        "[dependencies]\nescargot = '1'",
        "[dev-dependencies]\nescargot = '1'",
        "[workspace.dependencies]\nescargot = '1'",
        "[build-dependencies]\ncc = '1'\ncargo_metadata = '1'\nsubstrate-wasm-builder = '1'",
        "[build-dependencies]\nescargot = {package = 'other', version = '1'}",
        "build-dependencies = 1\ntarget = 1",
        "target.x = 1",
    ] {
        assert_eq!(builder(text), None, "{text}");
    }
}

#[test]
fn a_crate_under_the_name_of_its_workspace_is_found() {
    let root = "[workspace.dependencies]\nhelper = {package = 'escargot', version = '1'}\ncc = '1'";
    let root = Manifest::of(root);
    assert_eq!(root.renamed().len(), 1);
    let other = Manifest::of("[workspace.dependencies]\nhelper = {package = 'cc', version = '1'}");
    let renamed = [other.renamed().clone(), root.renamed().clone()];
    let member = Manifest::of("[build-dependencies]\nhelper.workspace = true");
    assert_eq!(member.builder(&renamed), Some("escargot"));
    assert_eq!(member.builder(&renamed[..1]), None);
    // Not inherited, so it is another crate.
    let member = Manifest::of("[build-dependencies]\nhelper = '1'");
    assert_eq!(member.builder(&renamed), None);
    let member = Manifest::of("[build-dependencies]\nhelper = {version = '1', workspace = false}");
    assert_eq!(member.builder(&renamed), None);
}

#[test]
fn cbindgen_builds_with_cargo_only_to_expand_macros() {
    let manifest = Manifest::of("[build-dependencies]\ncbindgen = '0.29'");
    assert_eq!(manifest.cbindgen(&[]), Some("cbindgen"));
    assert_eq!(manifest.builder(&[]), None);
    let plain = "cbindgen::generate(dir)";
    let reads = "Config::from_file(dir.join(\"cbindgen.toml\"))";
    for (script, settings) in [
        (plain, "[parse.expand]\ncrates = ['a']"),
        (plain, "[parse]\nexpand = ['a']"),
        (
            reads,
            "parse = {expand = {crates = ['a'], profile = 'release'}}",
        ),
        (plain, "[parse"),
        (plain, "parse.expand = 1"),
        ("Builder::new().with_parse_expand(&[\"a\"])", ""),
        ("Config::from_file(\"other.toml\")", ""),
        ("Config::from_file(\"../cbindgen.toml\")", ""),
        ("Config::from_file(format!(\"{dir}/../cbindgen.toml\"))", ""),
        ("Config::from_file(\"my-cbindgen.toml\")", ""),
    ] {
        let script = Script::of(script);
        assert!(script.is_expanding(Some(settings)), "{settings}");
    }
    for script in [
        plain,
        reads,
        "Config::from_file(format!(\"{}/cbindgen.toml\", dir))",
        "Config::from_file(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/cbindgen.toml\"))",
        "Config::from_file(\"./cbindgen.toml\")",
    ] {
        let script = Script::of(script);
        assert!(!script.is_doubtful() && !script.is_expanding(None));
        for settings in [
            "",
            "language = 'C'\n# [parse.expand]\n# crates = ['a']",
            "[parse]\nparse_deps = true\nexpand = []",
            "[parse.expand]\ncrates = []",
            "[parse.expand]\nall_features = true",
        ] {
            assert!(!script.is_expanding(Some(settings)), "{settings}");
        }
    }
}

/// These files come from other hosts, and an overflow of the stack would end `kleya`.
#[test]
fn a_manifest_with_very_deep_values_ends_nothing() {
    let deep = space_core::limits::HOST_FILES_SETTINGS_BYTES_MAX / 4;
    for text in [
        format!("{}a = 1", "a.".repeat(deep)),
        format!("[{}a]", "a.".repeat(deep)),
        format!("a = {}{}", "[".repeat(deep), "]".repeat(deep)),
        format!("a = {}", "{a=".repeat(deep)),
    ] {
        assert_eq!(Manifest::of(&text).scripts, ["build.rs"]);
        let _ = asks_to_expand(&text);
    }
}
