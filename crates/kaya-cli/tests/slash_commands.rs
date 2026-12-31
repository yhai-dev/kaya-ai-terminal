use kaya_cli::repl::{parse_slash_command, SlashCommand};

#[test]
fn recognizes_quit() {
    assert!(matches!(
        parse_slash_command("/quit"),
        Some(SlashCommand::Quit)
    ));
    assert!(matches!(
        parse_slash_command("/exit"),
        Some(SlashCommand::Quit)
    ));
}

#[test]
fn recognizes_help() {
    assert!(matches!(
        parse_slash_command("/help"),
        Some(SlashCommand::Help)
    ));
    assert!(matches!(
        parse_slash_command("/?"),
        Some(SlashCommand::Help)
    ));
}

#[test]
fn recognizes_new() {
    assert!(matches!(
        parse_slash_command("/new"),
        Some(SlashCommand::New)
    ));
}

#[test]
fn returns_none_for_non_slash() {
    assert!(parse_slash_command("hello world").is_none());
    assert!(parse_slash_command("").is_none());
}

#[test]
fn returns_none_for_unknown_slash() {
    assert!(parse_slash_command("/unknown").is_none());
}

#[test]
fn recognizes_config_subcommand() {
    assert!(matches!(
        parse_slash_command("/config show"),
        Some(SlashCommand::ConfigShow)
    ));
    assert!(
        matches!(parse_slash_command("/config get llm.model"), Some(SlashCommand::ConfigGet(s)) if s == "llm.model")
    );
}
