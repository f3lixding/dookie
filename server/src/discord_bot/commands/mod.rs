use serenity::all::CreateCommand;

pub(crate) mod grant_access;
pub(crate) mod media;
pub(crate) mod qbit;
pub(crate) mod recommendations;
pub(crate) mod system;

pub fn get_create_commands() -> Vec<CreateCommand> {
    let mut commands = vec![grant_access::register()];
    commands.extend(media::register());
    commands.extend(qbit::register());
    commands.extend(system::register());
    commands.push(recommendations::register());
    commands.push(CreateCommand::new("help").description("Show available bot commands"));
    commands.push(CreateCommand::new("version").description("Show the current Dookie version"));
    commands
}

pub fn help(is_admin: bool) -> String {
    let mut lines = vec!["Available commands:".to_string()];
    for command in get_create_commands() {
        // Use the registration itself so help stays in sync with names, options and descriptions.
        let command = serde_json::to_value(command).unwrap();
        let name = command["name"].as_str().unwrap();
        if system::is_admin_command(name) && !is_admin {
            continue;
        }
        let mut usage = format!("/{name}");
        if let Some(options) = command["options"].as_array() {
            for option in options {
                usage.push_str(&format!(" {}:<value>", option["name"].as_str().unwrap()));
            }
        }
        lines.push(format!(
            "`{usage}` — {}{}",
            command["description"].as_str().unwrap(),
            if system::is_admin_command(name) {
                " (admin only)"
            } else {
                ""
            },
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_lists_registered_commands_for_the_callers_permissions() {
        let member = help(false);
        let admin = help(true);
        assert!(member.contains("/search_movie query:<value>"));
        assert!(member.contains("/search_existing_movie tmdb_id:<value>"));
        assert!(member.contains("/search_existing_show tvdb_id:<value>"));
        assert!(member.contains("/recommendations"));
        assert!(
            admin.encode_utf16().count() <= 2000,
            "help exceeds Discord's message limit: {}",
            admin.encode_utf16().count()
        );
        assert!(member.contains("/help"));
        assert!(!member.contains("/restart_services"));
        assert!(admin.contains("`/scan_updates`"));
        assert!(admin.contains("`/remove_movie query:<value>`"));
        assert!(admin.contains("`/remove_show query:<value>`"));
        for name in ["grant_access", "remove_movie", "remove_show", "scan_updates"] {
            assert!(system::is_admin_command(name), "{name} must be admin-only");
            assert!(!member.contains(&format!("/{name}")));
        }
        for name in ["add_movie", "add_show"] {
            assert!(member.contains(&format!("/{name}")));
        }
        for command in get_create_commands() {
            let command = serde_json::to_value(command).unwrap();
            let name = command["name"].as_str().unwrap();
            assert!(admin.contains(&format!("/{name}")));
            assert!(!matches!(name, "delete_movie" | "delete_show"));
            if matches!(name, "remove_movie" | "remove_show") {
                let options = command["options"].as_array().unwrap();
                assert_eq!(options.len(), 1);
                assert_eq!(options[0]["name"], "query");
                assert_eq!(options[0]["type"], 3); // Discord's string option type
                assert_eq!(options[0]["required"], true);
            }
            if system::is_admin_command(name) {
                assert_eq!(command["default_member_permissions"], "8");
                assert_eq!(command["dm_permission"], false);
            }
        }
    }
}
