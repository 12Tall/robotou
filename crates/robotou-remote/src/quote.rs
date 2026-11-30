//! Quoting for the remote POSIX shell. `ssh` joins its command arguments with spaces and hands the
//! result to the remote login shell, so every argument robotou sends goes through [`sh_quote`].

/// `arg` quoted for a POSIX shell: plain words stay as they are, anything else is wrapped in single
/// quotes with each embedded `'` written as `'\''`.
pub fn sh_quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:@,+%".contains(&b));
    if plain {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

/// A command line of quoted words, e.g. `["git", "log", "-n", "1"]`.
pub fn sh_command(words: &[&str]) -> String {
    words
        .iter()
        .map(|word| sh_quote(word))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_words_stay_and_others_are_single_quoted() {
        assert_eq!(sh_quote("git"), "git");
        assert_eq!(sh_quote("src/main.rs"), "src/main.rs");
        assert_eq!(sh_quote(""), "''");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
        assert_eq!(sh_quote("$(rm -rf ~)"), "'$(rm -rf ~)'");
        assert_eq!(sh_command(&["echo", "a b", "c"]), "echo 'a b' c");
    }

    /// The local `sh` gets back exactly the words that were quoted.
    #[cfg(unix)]
    #[test]
    fn a_posix_shell_reads_back_the_original_words() {
        let words = [
            "plain",
            "with space",
            "quote ' inside",
            "$HOME and `ls` and $(id)",
            "back\\slash",
            "new\nline",
            "*",
            "",
            "émoji 🚀",
        ];
        let mut line = String::from("printf '%s\\0'");
        for word in words {
            line.push(' ');
            line.push_str(&sh_quote(word));
        }
        let out = std::process::Command::new("sh")
            .args(["-c", &line])
            .output()
            .expect("run sh");
        let text = String::from_utf8(out.stdout).unwrap();
        let back: Vec<&str> = text.split('\0').collect();
        assert_eq!(back[..words.len()], words);
    }
}
