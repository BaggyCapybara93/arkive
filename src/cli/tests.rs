use super::*;
use crate::test::TestDir;
use clap::CommandFactory;

#[test]
fn command_tree_is_valid_including_deferred_arguments() {
    let mut command = Cli::command();
    command.build();
    command.debug_assert();
}

#[test]
fn flattened_and_nested_commands_keep_their_public_syntax() {
    for args in [
        "metadata-init-lock",
        "copy source dest --exclude *.log",
        "compress --fast source dest.gz",
        "cleanup --scan-empty-dirs",
        "trash restore id --destination dest",
        "vault profile add path game source",
        "vault quota show path --json",
        "vault snapshot path --profile game --yes",
        "remote check --address 127.0.0.1:7474 --cert cert --token-file token",
        "ignore check path --root root",
        "rename path new",
    ] {
        Cli::try_parse_from(std::iter::once("arkive").chain(args.split_whitespace())).unwrap();
    }
}

#[test]
fn config_creation_is_opted_out_for_read_only_and_standalone_commands() {
    for (args, creates) in [
        ("config get verbose", false),
        ("batch jobs.json --plan", false),
        ("batch jobs.json", true),
        ("encrypt source dest", false),
        ("decrypt source dest", false),
        (
            "remote list --address 127.0.0.1:7474 --cert cert --token-file token",
            false,
        ),
        ("copy source dest", true),
    ] {
        let cli =
            Cli::try_parse_from(std::iter::once("arkive").chain(args.split_whitespace())).unwrap();
        assert_eq!(cli.command.creates_config(), creates, "{args}");
    }
}

#[test]
fn explicit_and_persisted_dry_runs_protect_files_and_config_can_be_reset() {
    let root = TestDir::new("cli-dry-run");
    let manager = ConfigManager::from_path(root.path().join("config.json"));
    let src = root.path().join("src");
    let dest = root.path().join("dest");
    std::fs::write(&src, "original").unwrap();
    let copy = |dry_run: bool| {
        let args = std::iter::once("arkive")
            .chain(dry_run.then_some("--dry-run"))
            .chain(["copy", src.to_str().unwrap(), dest.to_str().unwrap()]);
        let cli = Cli::try_parse_from(args).unwrap();
        cli.run(&manager).unwrap();
        assert!(!dest.exists());
    };
    copy(true);
    assert!(!manager.path().exists());
    let set = |value| {
        Cli::try_parse_from(["arkive", "config", "set", "dry-run", value])
            .unwrap()
            .run(&manager)
            .unwrap()
    };
    set("true");
    copy(false);
    set("false");
    assert!(!manager.load().unwrap().dry_run);
}
