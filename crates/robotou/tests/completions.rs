#[cfg(unix)]
mod unix {
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::sync::mpsc::{channel, Receiver};
    use std::time::{Duration, Instant};

    use portable_pty::{native_pty_system, Child, CommandBuilder, PtySize};

    fn robotou() -> &'static str {
        env!("CARGO_BIN_EXE_robotou")
    }

    fn available(program: &str) -> bool {
        Command::new(program).arg("--version").output().is_ok()
    }

    fn shell_available(program: &str) -> bool {
        if available(program) {
            return true;
        }
        if cfg!(target_os = "linux")
            && std::env::var_os("CI").is_some()
            && matches!(program, "zsh" | "fish")
        {
            panic!("{program} is required for completion tests on Linux CI");
        }
        eprintln!("{program} is not installed; its completion script was not run");
        false
    }

    fn completion_script(shell: &str, path: &Path) {
        let output = Command::new(robotou())
            .args(["completions", shell])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::write(path, output.stdout).unwrap();
    }

    const NAMES: [(&str, &str); 23] = [
        ("space name", "space"),
        ("double\"quote", "double"),
        ("single'quote", "single"),
        ("both'\"quotes", "both"),
        ("dollar$(touch x)", "dollar"),
        ("back`touch y`", "back"),
        ("semi;name", "semi"),
        ("amp&name", "amp"),
        ("star*name", "star"),
        ("has:colon", "has:"),
        ("~leading", "~l"),
        ("-leading", "./-l"),
        ("slash\\name", "slash"),
        ("bang!name", "bang"),
        ("left(name", "left"),
        ("right)name", "right"),
        ("brace{a,b}", "brace"),
        ("bracket[x]", "bracket"),
        ("hash#name", "hash"),
        ("equal=name", "equal"),
        ("less<name", "less"),
        ("pipe|name", "pipe"),
        ("日本語", "日"),
    ];

    fn test_folder() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, _) in NAMES {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        std::fs::create_dir(dir.path().join("control\u{1b}")).unwrap();
        dir
    }

    fn path_with_robotou() -> std::ffi::OsString {
        let mut paths = vec![Path::new(robotou()).parent().unwrap().to_path_buf()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        std::env::join_paths(paths).unwrap()
    }

    fn isolated_env(command: &mut Command, dir: &Path) {
        let home = dir.join("home");
        let config = dir.join("config");
        let data = dir.join("data");
        let cache = dir.join("cache");
        for path in [&home, &config, &data, &cache] {
            std::fs::create_dir_all(path).unwrap();
        }
        command
            .env("HOME", &home)
            .env("ZDOTDIR", &config)
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CACHE_HOME", &cache)
            .env("ROBOTOU_HOME", home)
            .env("PATH", path_with_robotou());
    }

    fn assert_safe_candidates(output: Output, dir: &Path) {
        assert!(
            output.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout
                .chars()
                .all(|c| !c.is_control() || matches!(c, '\n' | '\t')),
            "control character in {stdout:?}"
        );
        for name in [
            "space name",
            "dollar$(touch x)",
            "~leading",
            "has:colon",
            "日本語",
        ] {
            assert!(stdout.contains(name), "{name:?} not in {stdout:?}");
        }
        assert!(!dir.join("x").exists(), "a completion name was executed");
        assert!(!dir.join("y").exists(), "a completion name was executed");
    }

    struct Bash {
        child: Box<dyn Child + Send + Sync>,
        writer: Box<dyn Write + Send>,
        output: Receiver<Vec<u8>>,
        seen: Vec<u8>,
        _master: Box<dyn portable_pty::MasterPty + Send>,
    }

    impl Bash {
        fn start(dir: &Path, script: &Path, record: &Path) -> Self {
            let pair = native_pty_system()
                .openpty(PtySize {
                    rows: 24,
                    cols: 160,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            let mut command = CommandBuilder::new("bash");
            command.args(["--norc", "-i"]);
            command.cwd(dir);
            command.env("TERM", "xterm");
            command.env("PATH", path_with_robotou());
            command.env("HOME", dir.join("home"));
            command.env("ZDOTDIR", dir.join("config"));
            command.env("XDG_CONFIG_HOME", dir.join("config"));
            command.env("XDG_DATA_HOME", dir.join("data"));
            command.env("XDG_CACHE_HOME", dir.join("cache"));
            command.env("ROBOTOU_HOME", dir.join("robotou-home"));
            command.env("SCRIPT", script);
            command.env("RECORD", record);
            let child = pair.slave.spawn_command(command).unwrap();
            drop(pair.slave);
            let mut reader = pair.master.try_clone_reader().unwrap();
            let (tx, output) = channel();
            std::thread::spawn(move || {
                let mut bytes = [0; 4096];
                while let Ok(n) = reader.read(&mut bytes) {
                    if n == 0 || tx.send(bytes[..n].to_vec()).is_err() {
                        break;
                    }
                }
            });
            let mut bash = Self {
                child,
                writer: pair.master.take_writer().unwrap(),
                output,
                seen: Vec::new(),
                _master: pair.master,
            };
            bash.send(
                "PS1=; PS2=; set -H; bind 'set show-all-if-ambiguous on'; . \"$SCRIPT\"; n=0; robotou() { n=$((n+1)); printf '%s\\0' \"$@\" > \"$RECORD.$n\"; printf '__CALLED_%s__\\n' \"$n\"; }; printf '__READY__\\n'\n",
            );
            bash.wait_for("__READY__");
            bash
        }

        fn send(&mut self, text: &str) {
            self.writer.write_all(text.as_bytes()).unwrap();
            self.writer.flush().unwrap();
        }

        fn wait_for(&mut self, text: &str) {
            let started = Instant::now();
            while !String::from_utf8_lossy(&self.seen).contains(text) {
                let left = Duration::from_secs(10).saturating_sub(started.elapsed());
                let bytes = self.output.recv_timeout(left).unwrap_or_else(|_| {
                    panic!(
                        "bash did not print {text:?}: {:?}",
                        String::from_utf8_lossy(&self.seen)
                    )
                });
                self.seen.extend_from_slice(&bytes);
            }
        }

        fn output_len(&mut self) -> usize {
            while let Ok(bytes) = self.output.try_recv() {
                self.seen.extend_from_slice(&bytes);
            }
            self.seen.len()
        }

        fn wait_for_completed_folder(&mut self, start: usize, prefix: &str) {
            let started = Instant::now();
            loop {
                let output = &self.seen[start..];
                let finished = output
                    .iter()
                    .rposition(|byte| *byte == b'/')
                    .is_some_and(|slash| {
                        output[slash + 1..]
                            .iter()
                            .all(|byte| byte.is_ascii_control() || matches!(byte, b'\'' | b'"'))
                    });
                if String::from_utf8_lossy(output).contains(prefix) && finished {
                    return;
                }
                let left = Duration::from_secs(10).saturating_sub(started.elapsed());
                let bytes = self.output.recv_timeout(left).unwrap_or_else(|_| {
                    panic!(
                        "bash did not finish completion: {:?}",
                        String::from_utf8_lossy(&self.seen[start..])
                    )
                });
                self.seen.extend_from_slice(&bytes);
            }
        }

        fn recorded_arguments(&mut self, record: &Path, call: usize) -> Vec<u8> {
            self.wait_for(&format!("__CALLED_{call}__"));
            std::fs::read(format!("{}.{call}", record.display())).unwrap()
        }
    }

    impl Drop for Bash {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn bash_tab_inserts_every_name_as_one_literal_argument() {
        if !shell_available("bash") {
            return;
        }
        let dir = test_folder();
        let script = dir.path().join("robotou.bash");
        let record = dir.path().join("arguments");
        let home_folder = dir.path().join("home/home space");
        std::fs::create_dir_all(&home_folder).unwrap();
        completion_script("bash", &script);
        let mut bash = Bash::start(dir.path(), &script, &record);
        let mut call = 0;
        for quote in ["", "'", "\""] {
            for (name, prefix) in NAMES {
                if quote == "\"" && name.contains('!') {
                    continue;
                }
                call += 1;
                let output = bash.output_len();
                bash.send(&format!("robotou {quote}{prefix}\t"));
                bash.wait_for_completed_folder(output, prefix);
                bash.send("\n");
                let path = PathBuf::from(format!("{}.{call}", record.display()));
                let started = Instant::now();
                while !path.exists() {
                    assert!(
                        started.elapsed() < Duration::from_secs(10),
                        "bash did not run completed {name:?}: {:?}",
                        String::from_utf8_lossy(&bash.seen)
                    );
                    if let Ok(bytes) = bash.output.recv_timeout(Duration::from_millis(20)) {
                        bash.seen.extend_from_slice(&bytes);
                    }
                }
                bash.wait_for(&format!("__CALLED_{call}__"));
                let bytes = std::fs::read(path).unwrap();
                let expected = if prefix.starts_with("./") {
                    format!("./{name}/\0")
                } else {
                    format!("{name}/\0")
                };
                assert_eq!(
                    bytes,
                    expected.as_bytes(),
                    "quote {quote:?}; bash output: {:?}",
                    String::from_utf8_lossy(&bash.seen)
                );
            }
        }

        // A completed quoted folder can be continued after its closing quote.
        for quote in ["", "'", "\""] {
            std::fs::create_dir_all(dir.path().join("space name/deeper")).unwrap();
            call += 1;
            let output = bash.output_len();
            bash.send(&format!("robotou {quote}space\tdeep\t"));
            bash.wait_for_completed_folder(output, "deeper");
            bash.send("\n");
            bash.wait_for(&format!("__CALLED_{call}__"));
            assert_eq!(
                String::from_utf8(std::fs::read(format!("{}.{call}", record.display())).unwrap())
                    .unwrap(),
                "space name/deeper/\0",
                "continued quote {quote:?}; bash output: {:?}",
                String::from_utf8_lossy(&bash.seen)
            );
        }

        // Quotes can begin and end inside a word, and an escaped space can precede a slash.
        std::fs::create_dir_all(dir.path().join("dir/space name/deeper")).unwrap();
        std::fs::create_dir_all(dir.path().join("a b/child")).unwrap();
        for (typed, shown, expected) in [
            ("dir/\"sp", "space name", "dir/space name/"),
            ("\"a b\"/c", "child", "a b/child/"),
            ("a\\ b/c", "child", "a b/child/"),
        ] {
            call += 1;
            let output = bash.output_len();
            bash.send(&format!("robotou {typed}\t"));
            bash.wait_for_completed_folder(output, shown);
            bash.send("\n");
            bash.wait_for(&format!("__CALLED_{call}__"));
            assert_eq!(
                String::from_utf8(std::fs::read(format!("{}.{call}", record.display())).unwrap())
                    .unwrap(),
                format!("{expected}\0"),
                "typed {typed:?}; bash output: {:?}",
                String::from_utf8_lossy(&bash.seen)
            );
        }

        // Several names match: without quotes what they share is inserted first, and must be safe
        // too. Inside quotes nothing is inserted, so the rest is typed in that quote's form.
        for end in ["a", "b"] {
            std::fs::create_dir(dir.path().join(format!("twin$(touch x)`touch y`\\{end}")))
                .unwrap();
        }
        for (quote, rest) in [
            ("", "b"),
            ("'", "$(touch x)`touch y`\\b"),
            ("\"", "\\$(touch x)\\`touch y\\`\\\\b"),
        ] {
            call += 1;
            let output = bash.output_len();
            bash.send(&format!("robotou {quote}twin\t{rest}\t"));
            bash.wait_for_completed_folder(output, "twin");
            bash.send("\n");
            bash.wait_for(&format!("__CALLED_{call}__"));
            assert_eq!(
                String::from_utf8(std::fs::read(format!("{}.{call}", record.display())).unwrap())
                    .unwrap(),
                "twin$(touch x)`touch y`\\b/\0",
                "quote {quote:?}; bash output: {:?}",
                String::from_utf8_lossy(&bash.seen)
            );
        }

        // History expansion cannot safely represent ! inside an open double quote.
        let output = bash.output_len();
        bash.send("robotou \"bang\t");
        let started = Instant::now();
        while !bash.seen[output..].contains(&7) {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "bash did not reject a double-quoted ! name: {:?}",
                String::from_utf8_lossy(&bash.seen[output..])
            );
            // A quiet moment is not a failure; only the overall deadline is.
            if let Ok(bytes) = bash.output.recv_timeout(Duration::from_millis(20)) {
                bash.seen.extend_from_slice(&bytes);
            }
        }
        bash.send("\u{3}");
        std::thread::sleep(Duration::from_millis(50));
        let reset = bash.output_len();
        bash.send("printf '__RESET__\\n'\n");
        let started = Instant::now();
        while String::from_utf8_lossy(&bash.seen[reset..])
            .matches("__RESET__")
            .count()
            < 2
        {
            assert!(started.elapsed() < Duration::from_secs(10));
            // A quiet moment is not a failure; only the overall deadline is.
            if let Ok(bytes) = bash.output.recv_timeout(Duration::from_millis(20)) {
                bash.seen.extend_from_slice(&bytes);
            }
        }

        call += 1;
        let output = bash.output_len();
        bash.send("robotou ~/home\t");
        bash.wait_for_completed_folder(output, "~/home");
        bash.send("\n");
        let path = PathBuf::from(format!("{}.{call}", record.display()));
        bash.wait_for(&format!("__CALLED_{call}__"));
        assert_eq!(
            std::fs::read(path).unwrap(),
            format!("{}/\0", home_folder.display()).as_bytes(),
            "a bare ~/ kept tilde expansion"
        );

        assert!(!dir.path().join("x").exists());
        assert!(!dir.path().join("y").exists());
    }

    #[test]
    fn bash_tab_does_not_insert_a_partial_escape_for_ambiguous_names() {
        if !shell_available("bash") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "pair alpha",
            "pair(beta",
            "edge日本'alpha",
            "edge日本\"beta",
        ] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let script = dir.path().join("robotou.bash");
        let record = dir.path().join("arguments");
        completion_script("bash", &script);
        let mut bash = Bash::start(dir.path(), &script, &record);

        let output = bash.output_len();
        bash.send("robotou pair\t --help\n");
        assert_eq!(bash.recorded_arguments(&record, 1), b"pair\0--help\0");
        let shown = String::from_utf8_lossy(&bash.seen[output..]);
        assert!(
            shown.contains("alpha/") && shown.contains("beta/"),
            "{shown:?}"
        );

        for (call, quote) in ["", "'", "\""].into_iter().enumerate() {
            let output = bash.output_len();
            bash.send(&format!("robotou {quote}edge日本\t{quote} --help\n"));
            assert_eq!(
                bash.recorded_arguments(&record, call + 2),
                "edge日本\0--help\0".as_bytes(),
                "quote {quote:?}; bash output: {:?}",
                String::from_utf8_lossy(&bash.seen)
            );
            let shown = String::from_utf8_lossy(&bash.seen[output..]);
            assert!(
                shown.contains("alpha/") && shown.contains("beta/"),
                "{shown:?}"
            );
        }
    }

    #[test]
    fn bash_tab_inside_quotes_lists_names_that_share_a_part_and_keeps_the_quote_open() {
        if !shell_available("bash") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for name in ["team alpha one", "team beta two"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let script = dir.path().join("robotou.bash");
        let record = dir.path().join("arguments");
        completion_script("bash", &script);
        let mut bash = Bash::start(dir.path(), &script, &record);

        // Without quotes the shared `team ` is inserted, escaped; inside quotes nothing is, so
        // the rest is typed and the second Tab completes the one name left.
        for (call, (quote, rest)) in [("", "alpha\\ o"), ("'", "m alpha o"), ("\"", "m alpha o")]
            .into_iter()
            .enumerate()
        {
            let output = bash.output_len();
            bash.send(&format!("robotou {quote}tea\t"));
            let started = Instant::now();
            let wanted = if quote.is_empty() {
                "team\\ "
            } else {
                "beta two/"
            };
            while !String::from_utf8_lossy(&bash.seen[output..]).contains(wanted) {
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "no list for quote {quote:?}: {:?}",
                    String::from_utf8_lossy(&bash.seen[output..])
                );
                if let Ok(bytes) = bash.output.recv_timeout(Duration::from_millis(20)) {
                    bash.seen.extend_from_slice(&bytes);
                }
            }
            let output = bash.output_len();
            bash.send(&format!("{rest}\t"));
            bash.wait_for_completed_folder(output, "one");
            bash.send(" --help\n");
            assert_eq!(
                bash.recorded_arguments(&record, call + 1),
                b"team alpha one/\0--help\0",
                "quote {quote:?}; bash output: {:?}",
                String::from_utf8_lossy(&bash.seen)
            );
        }
    }

    #[test]
    fn bash_tab_lists_ambiguous_names_with_the_open_quotes_quote() {
        if !shell_available("bash") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for name in ["S'Alpha", "S'Beta", "D\"Alpha", "D\"Beta"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let script = dir.path().join("robotou.bash");
        let record = dir.path().join("arguments");
        completion_script("bash", &script);
        let mut bash = Bash::start(dir.path(), &script, &record);

        for (call, (quote, prefix, rest, expected)) in [
            ("'", "S", "'\\''A", "S'Alpha/"),
            ("\"", "D", "\\\"A", "D\"Alpha/"),
        ]
        .into_iter()
        .enumerate()
        {
            let output = bash.output_len();
            bash.send(&format!("robotou {quote}{prefix}\t"));
            let started = Instant::now();
            while !["Alpha/", "Beta/"]
                .iter()
                .all(|name| String::from_utf8_lossy(&bash.seen[output..]).contains(name))
            {
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "no list for quote {quote:?}: {:?}",
                    String::from_utf8_lossy(&bash.seen[output..])
                );
                if let Ok(bytes) = bash.output.recv_timeout(Duration::from_millis(20)) {
                    bash.seen.extend_from_slice(&bytes);
                }
            }
            let output = bash.output_len();
            bash.send(&format!("{rest}\t"));
            bash.wait_for_completed_folder(output, "Alpha");
            bash.send(" --help\n");
            assert_eq!(
                bash.recorded_arguments(&record, call + 1),
                format!("{expected}\0--help\0").as_bytes(),
                "quote {quote:?}; bash output: {:?}",
                String::from_utf8_lossy(&bash.seen)
            );
        }
    }

    #[test]
    fn bash_tab_uses_the_colon_boundary_before_a_quoted_part() {
        if !shell_available("bash") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a:b:c/child")).unwrap();
        let script = dir.path().join("robotou.bash");
        let record = dir.path().join("arguments");
        completion_script("bash", &script);
        let mut bash = Bash::start(dir.path(), &script, &record);

        for (call, quote) in ["'", "\""].into_iter().enumerate() {
            let output = bash.output_len();
            bash.send(&format!("robotou a:{quote}b:c{quote}/ch\t"));
            bash.wait_for_completed_folder(output, "child");
            bash.send(" --help\n");
            assert_eq!(
                bash.recorded_arguments(&record, call + 1),
                b"a:b:c/child/\0--help\0",
                "quote {quote:?}; bash output: {:?}",
                String::from_utf8_lossy(&bash.seen)
            );
        }
    }

    #[test]
    fn bash_tab_continues_inside_a_backslash_named_folder() {
        if !shell_available("bash") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("slash\\name/deeper")).unwrap();
        let script = dir.path().join("robotou.bash");
        let record = dir.path().join("arguments");
        completion_script("bash", &script);
        let mut bash = Bash::start(dir.path(), &script, &record);

        for (call, quote) in ["", "'", "\""].into_iter().enumerate() {
            let output = bash.output_len();
            bash.send(&format!("robotou {quote}slash\t"));
            bash.wait_for_completed_folder(output, "slash");
            let output = bash.output_len();
            bash.send("deep\t");
            bash.wait_for_completed_folder(output, "deeper");
            bash.send(" --help\n");
            assert_eq!(
                bash.recorded_arguments(&record, call + 1),
                b"slash\\name/deeper/\0--help\0",
                "quote {quote:?}; bash output: {:?}",
                String::from_utf8_lossy(&bash.seen)
            );
        }
    }

    #[test]
    fn the_bash_script_lists_untrusted_folder_names_as_data() {
        if !shell_available("bash") {
            return;
        }
        let dir = test_folder();
        let script = dir.path().join("robotou.bash");
        completion_script("bash", &script);
        assert!(
            !std::fs::read_to_string(&script)
                .unwrap()
                .contains("filenames"),
            "bash must insert only the quoting the script supplied"
        );
        let command = "source \"$SCRIPT\"; COMP_WORDS=(robotou ''); COMP_CWORD=1; COMP_LINE='robotou '; COMP_POINT=8; _robotou_complete; printf '%s\\n' \"${COMPREPLY[@]}\"";
        let mut process = Command::new("bash");
        process
            .args(["--norc", "-c", command])
            .current_dir(dir.path())
            .env("SCRIPT", &script);
        isolated_env(&mut process, dir.path());
        let output = process.output().unwrap();
        assert!(
            output.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout
                .chars()
                .all(|c| !c.is_control() || matches!(c, '\n' | '\t')),
            "control character in {stdout:?}"
        );
        for name in [
            "space\\ name/",
            "dollar\\$\\(touch\\ x\\)/",
            "\\~leading/",
            "has:colon/",
            "日本語/",
        ] {
            assert!(stdout.contains(name), "{name:?} not in {stdout:?}");
        }
        assert!(!dir.path().join("x").exists());
        assert!(!dir.path().join("y").exists());
    }

    #[test]
    fn the_zsh_script_completes_untrusted_folder_names_as_data() {
        if !shell_available("zsh") {
            return;
        }
        let dir = test_folder();
        let script = dir.path().join("_robotou");
        completion_script("zsh", &script);
        let command = "source \"$SCRIPT\"; compadd() { local after=0; for arg in \"$@\"; do if (( after )); then print -r -- \"$arg\"; elif [[ $arg == -- ]]; then after=1; fi; done }; words=(robotou ''); CURRENT=2; _robotou";
        let mut process = Command::new("zsh");
        process
            .args(["-f", "-c", command])
            .current_dir(dir.path())
            .env("SCRIPT", &script);
        isolated_env(&mut process, dir.path());
        assert_safe_candidates(process.output().unwrap(), dir.path());
        assert!(!dir.path().join("home/.zcompdump").exists());
    }

    #[test]
    fn the_fish_script_completes_untrusted_folder_names_as_data() {
        if !shell_available("fish") {
            return;
        }
        let dir = test_folder();
        let script = dir.path().join("robotou.fish");
        completion_script("fish", &script);
        let command = "source \"$SCRIPT\"; complete -C 'robotou '";
        let mut process = Command::new("fish");
        process
            .args(["--no-config", "-c", command])
            .current_dir(dir.path())
            .env("SCRIPT", &script);
        isolated_env(&mut process, dir.path());
        assert_safe_candidates(process.output().unwrap(), dir.path());
    }

    /// The words the script passes on, with the cursor in an interactive line that goes on after it.
    #[test]
    fn the_fish_script_passes_the_words_after_the_cursor() {
        if !shell_available("fish") {
            return;
        }
        let dir = test_folder();
        let script = dir.path().join("robotou.fish");
        completion_script("fish", &script);
        // `commandline` answers only in an interactive fish: a stand-in gives its answers for
        // `robotou al| --session work` and `robotou | --session work`.
        let command = r#"source "$SCRIPT"
function commandline
    switch "$argv"
        case -opc; echo robotou
        case -op; echo robotou; test -n "$AT"; and echo $AT; echo --session; echo work
        case -t -ct; test -n "$AT"; and echo $AT
    end
end
set -g AT al; __robotou_complete
set -g AT ''; __robotou_complete"#;
        // A stand-in for robotou that says what it was given.
        let bin = dir.path().join("stand-in");
        std::fs::create_dir(&bin).unwrap();
        let program = bin.join("robotou");
        std::fs::write(&program, "#!/bin/sh\nIFS='|'\nprintf '%s\\n' \"$*\"\n").unwrap();
        std::fs::set_permissions(
            &program,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .unwrap();
        let mut process = Command::new("fish");
        process
            .args(["--no-config", "-c", command])
            .env("SCRIPT", &script);
        isolated_env(&mut process, dir.path());
        process.env("PATH", path);
        let output = process.output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "__complete|0|--|al|--session|work\n__complete|0|--||--session|work\n",
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(windows)]
mod windows {
    use std::process::Command;

    fn powershell() -> Option<&'static str> {
        ["pwsh", "powershell"].into_iter().find(|program| {
            Command::new(program)
                .arg("-NoProfile")
                .arg("-Command")
                .arg("exit 0")
                .status()
                .is_ok()
        })
    }

    #[test]
    fn the_powershell_script_quotes_completion_text() {
        let Some(shell) = powershell() else {
            eprintln!("PowerShell is not installed; its completion script was not run");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a space")).unwrap();
        std::fs::create_dir(dir.path().join("dollar$(touch x)")).unwrap();
        let script = dir.path().join("robotou.ps1");
        let output = Command::new(env!("CARGO_BIN_EXE_robotou"))
            .args(["completions", "powershell"])
            .output()
            .unwrap();
        assert!(output.status.success());
        std::fs::write(&script, output.stdout).unwrap();
        // In the second line the cursor is after `--fr`, with more words behind it.
        let command =
            ". $env:SCRIPT; (TabExpansion2 'robotou ' 8).CompletionMatches.CompletionText; \
             '--'; (TabExpansion2 'robotou --fr --session work' 12).CompletionMatches.CompletionText";
        let program = std::path::Path::new(env!("CARGO_BIN_EXE_robotou"));
        let path = std::env::join_paths(
            std::iter::once(program.parent().unwrap().to_path_buf()).chain(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            )),
        )
        .unwrap();
        let output = Command::new(shell)
            .args(["-NoProfile", "-Command", command])
            .current_dir(dir.path())
            .env("SCRIPT", &script)
            .env("PATH", path)
            .env("HOME", dir.path().join("home"))
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env("XDG_CACHE_HOME", dir.path().join("cache"))
            .env("ROBOTOU_HOME", dir.path().join("robotou-home"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let (first, second) = stdout.split_once("--\r\n").expect("two answers");
        assert!(first.contains("'a space/'"), "{stdout}");
        assert!(first.contains("'dollar$(touch x)/'"), "{stdout}");
        assert_eq!(second.trim(), "--fresh", "{stdout}");
        assert!(!dir.path().join("x").exists());
    }
}
