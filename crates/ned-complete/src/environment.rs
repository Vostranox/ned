// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

pub fn secret(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    let within = [
        "TOKEN",
        "KEY",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "PASSPHRASE",
        "CREDENTIAL",
        "AUTH",
    ];
    within.iter().any(|word| up.contains(word))
        || up
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| secret_word(word, &up))
}

fn secret_word(word: &str, name: &str) -> bool {
    match word {
        "COOKIE" | "CREDS" | "JWT" | "OTP" | "PAT" | "PIN" | "PSK" | "PW" => true,
        // A program that asks for a password, and words that only end like one.
        "ASKPASS" | "BYPASS" | "COMPASS" => false,
        // Bare PWD names a directory.
        "PWD" => name != "PWD",
        "OLDPWD" => false,
        _ => word.ends_with("PASS") || word.ends_with("PWD"),
    }
}

pub fn shown_value<'a>(name: &str, value: &'a str) -> &'a str {
    if secret(name) { "(hidden)" } else { value }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annotations_and_echo_hide_sensitive_values() {
        assert_eq!(shown_value("My_Api_Key", "sensitive"), "(hidden)");
        assert_eq!(shown_value("PAGER", "less"), "less");
    }

    #[test]
    fn names_that_hold_secrets_are_recognised() {
        for name in [
            "BORG_PASSPHRASE",
            "DB_PASS",
            "SMTP_PASS",
            "SSHPASS",
            "MYSQL_PWD",
            "PGPASSWORD",
            "GITHUB_TOKEN",
            "GITHUB_PAT",
            "NPM_CREDS",
            "SESSION_COOKIE",
            "GPG_PIN",
            "DbPass",
            "Db-Pwd",
        ] {
            assert!(secret(name), "{name}");
        }
        for name in [
            "PAGER",
            "PATH",
            "PWD",
            "OLDPWD",
            "SSH_ASKPASS",
            "SUDO_ASKPASS",
            "PGPASSFILE",
            "COMPASS_DIR",
            "COMPASS",
            "BYPASS",
            "PASSENGER_ROOT",
            "SPINNER",
            "COMPAT",
        ] {
            assert!(!secret(name), "{name}");
        }
    }
}
