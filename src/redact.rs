//! Takes logins out of remote addresses before they are printed. Depends on no other module,
//! so `tests/notes_guard_test.rs` can use it too.

use regex_lite::{Captures, Regex, escape};

const LONGEST_HOST: usize = 255;
/// Shorter passwords can be ordinary words, so they are only hidden inside an address.
const LONG_ENOUGH_FOR_A_TOKEN: usize = 16;

/// `text` without the user part of its `scheme://` addresses.
pub fn redact(text: &str) -> String {
    // A quote with a letter, digit or `@` after it is inside a password, not at its end.
    let address = r#"://(?:[^\s'"`<>]|['"`][^\x00-/:-?\[-`{-~])*"#;
    replace(text, address, |found| {
        let mut shown = String::new();
        let mut rest = &found[0];
        // More addresses can follow without a space.
        while let Some(scheme_end) = rest.find("://") {
            let (before, address) = rest.split_at(scheme_end + 3);
            shown.push_str(before);
            rest = &address[login_len(address)..];
        }
        shown + rest
    })
}

/// A remote address without its user part. A plain `git@` stays.
pub fn redact_address(address: &str) -> String {
    let (scheme, _, rest) = split_login(address);
    format!("{scheme}{rest}")
}

/// `redact` for what Git or ssh printed about `remote`, which can repeat its password or
/// token anywhere. A plain user name stays.
pub fn redact_remote(text: &str, remote: &str) -> String {
    let (scheme, login, _) = split_login(remote);
    let login = login.strip_suffix('@').unwrap_or(login);
    let login = login.trim_start_matches(['[', '/']);
    let (user, password) = login.split_once(':').unwrap_or((login, ""));
    // Git may drop only what is before the first `@`.
    let end = password.split_once('@').map_or("", |(_, end)| end);
    // Only ssh prints the user without the address, and a name can look like a token.
    let is_http = ["http://", "https://"]
        .iter()
        .any(|http| scheme.eq_ignore_ascii_case(http));
    let token = Some(user).filter(|user| !is_http && looks_like_token(&percent_decoded(user)));

    // ssh gets the login decoded, and doubles a `\`.
    let pattern = |secret: &str| escape(secret).replace(r"\\", r"\\+");
    let (mut whole, mut starts, mut short) = (Vec::new(), Vec::new(), Vec::new());
    for secret in [password, end, token.unwrap_or_default()] {
        for secret in [secret.to_string(), percent_decoded(secret)] {
            let mut ends = secret.char_indices().map(|(at, c)| at + c.len_utf8());
            match ends.nth(LONG_ENOUGH_FOR_A_TOKEN - 1) {
                Some(start) => {
                    // Git cuts long messages, so the start is enough.
                    starts.push(pattern(&secret[..start]));
                    whole.push(pattern(&secret));
                }
                None if secret.is_empty() => {}
                None => short.push(pattern(&secret)),
            }
        }
    }
    let mut shown = text.to_string();
    if !whole.is_empty() {
        whole.append(&mut starts);
        let found = format!(r#"(?:{})[^\s'"@:/\\,;)]*"#, whole.join("|"));
        shown = replace(&shown, &found, |_| "***".to_string());
    }
    if !short.is_empty() {
        let found = format!("(:(?://)?)(?:{})@", short.join("|"));
        shown = replace(&shown, &found, |found| format!("{}***@", &found[1]));
    }
    redact(&shown)
}

/// In any case, because ssh prints hosts in lower.
fn replace(text: &str, found: &str, shown: impl Fn(&Captures) -> String) -> String {
    match Regex::new(&format!("(?i){found}")) {
        Ok(found) => found.replace_all(text, shown).into_owned(),
        Err(_) => "***".to_string(),
    }
}

fn looks_like_token(name: &str) -> bool {
    name.len() >= LONG_ENOUGH_FOR_A_TOKEN
        && !name.contains('.')
        && name.contains(|c: char| c.is_ascii_digit())
}

/// The scheme with its `://`, the user part, and the rest.
fn split_login(address: &str) -> (&str, &str, &str) {
    let scheme_len = address.find("://").map_or(0, |at| at + 3);
    let (scheme, rest) = address.split_at(scheme_len);
    let login = if scheme.is_empty() {
        login_len_without_scheme(rest)
    } else {
        login_len(rest)
    };
    let (login, rest) = rest.split_at(login);
    (scheme, login, rest)
}

/// How much of what follows `://` comes before the host.
fn login_len(address: &str) -> usize {
    let authority = address.split(['/', '?', '#']).next().unwrap_or_default();
    let after_last = |text: &str| text.rfind('@').map_or(0, |at| at + 1);
    let login = after_last(authority);
    let host = &authority[login..];
    // A bare `/` in a password ends the host early, which leaves a strange one.
    let has_password = authority[..login].contains(':');
    let cut_short = match host.split_once(':') {
        _ if host.starts_with('[') => false,
        Some((_, port)) if !port.bytes().all(|byte| byte.is_ascii_digit()) => true,
        _ => has_password && !host.contains('.'),
    };
    if cut_short {
        return login.max(after_last(address));
    }
    // Too long for a host, so a token whose `@` was cut off.
    if login == 0 && authority.len() > LONGEST_HOST {
        return authority.len();
    }
    login
}

fn login_len_without_scheme(address: &str) -> usize {
    let drive = address.as_bytes().get(1..3);
    let is_path = address.starts_with(['.', '~', '\\'])
        || (address.starts_with('/') && !address.starts_with("//"))
        || matches!(drive, Some(b":\\" | b":/"));
    if is_path {
        return 0;
    }
    let first = address.split('/').next().unwrap_or_default();
    let host = first.split(':').next().unwrap_or_default();
    if let Some(at) = first.rfind('@') {
        let is_plain = first[..at].trim_start_matches('[') == "git";
        return if is_plain { 0 } else { at + 1 };
    }
    let Some(at) = address.rfind('@') else {
        return if looks_like_token(host) {
            host.len()
        } else {
            0
        };
    };
    let after = address[at + 1..].split(['/', ':']).next();
    let names_a_host = after.is_some_and(|after| after.contains('.'));
    if host.contains('.') && !names_a_host {
        return 0;
    }
    at + 1
}

fn percent_decoded(text: &str) -> String {
    let mut bytes = Vec::new();
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        let code = after.get(..2).filter(|_| *first == b'%');
        let code = code.and_then(|code| std::str::from_utf8(code).ok());
        let byte = code.and_then(|code| u8::from_str_radix(code, 16).ok());
        bytes.push(byte.unwrap_or(*first));
        rest = if byte.is_some() { &after[2..] } else { after };
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "ghp_FAKE0123456789abcdefghijABCDEFGHIJ";

    fn check(cases: &[(&str, &str)], redact: impl Fn(&str) -> String) {
        for (text, expected) in cases {
            let text = text.replace("TOKEN", TOKEN);
            assert_eq!(redact(&text), *expected, "{text}");
        }
    }

    #[test]
    fn logins_leave_the_addresses_in_a_text() {
        let long = "x".repeat(5000);
        check(
            &[
                ("https://TOKEN@github.com/a/b", "https://github.com/a/b"),
                ("https://me:TOKEN@github.com", "https://github.com"),
                ("ssh://me:TOKEN@h.com:22/a", "ssh://h.com:22/a"),
                (
                    "could not read Password for 'https://TOKEN@github.com': terminal",
                    "could not read Password for 'https://github.com': terminal",
                ),
                (
                    "a https://TOKEN@h.com/a, (http://b:TOKEN@i.com)\nssh://TOKEN@j.com.",
                    "a https://h.com/a, (http://i.com)\nssh://j.com.",
                ),
                (
                    "https://a:TOKEN@h.com,https://b:TOKEN@i.com",
                    "https://h.com,https://i.com",
                ),
                // `@`, `/`, `#`, quotes and percent-encoding in the password.
                ("https://me:p@ssTOKEN@h.com/a", "https://h.com/a"),
                ("https://me:p/ssTOKEN@h.com/a", "https://h.com/a"),
                ("https://me:p@s/TOKEN@h.com/a", "https://h.com/a"),
                ("https://me:p#sTOKEN@h.com/a", "https://h.com/a"),
                ("'https://me:p'sTOKEN@h.com/a': no", "'https://h.com/a': no"),
                ("https://m%40e:p%2FsTOKEN@h.com/a", "https://h.com/a"),
                (
                    "https://me:\u{fffd}TOKEN@h.com/\u{fffd}",
                    "https://h.com/\u{fffd}",
                ),
                ("https://me:TOKEN@[::1]:80/a", "https://[::1]:80/a"),
                ("bad::https://TOKEN@h.com/a", "bad::https://h.com/a"),
                (
                    "a://b://TOKEN@h.com'x://me:p/TOKEN@i.com' ://TOKEN@j.com",
                    "a://b://h.com'x://i.com' ://j.com",
                ),
                // Without a password, a `/` can't be part of one.
                (
                    "ssh://alice@gitserver/team/notes@v2.git",
                    "ssh://gitserver/team/notes@v2.git",
                ),
                ("ssh://me:p@s/TOKEN@gitserver/a", "ssh://gitserver/a"),
                (&format!("https://{long}@h.com/a"), "https://h.com/a"),
                // Git cuts its messages at 4096 bytes, which can lose the `@`.
                (&format!("no 'https://{long}"), "no 'https://"),
            ],
            redact,
        );
    }

    #[test]
    fn a_text_without_a_login_stays_as_it_is() {
        let texts = [
            "",
            "://",
            "https://",
            "https://github.com/acme/notes@v2.git",
            "https://github.com:443/acme/notes@v2",
            "http://[::1]:80/a@b.com",
            "https://github.com: see me@example.com",
            "Get \"https://api.github.com\": me@example.com",
            "<https://github.com> me@example.com",
            "https://github.com\nme@example.com",
            "file:///Users/me@corp.com/notes",
            "Author: Me <me@example.com>",
            "Signed-off-by: me@example.com",
            "error: Unable to create '/Users/me@corp.com/n/.git/index.lock': File exists.",
            " ! [rejected]        main -> main (non-fast-forward)\r\n ! [rejected] x (fetch first)",
            "git@github.com:acme/notes.git",
            "CONFLICT (content): Merge conflict in me@corp.com/a:b.md \u{fffd}é",
        ];
        for text in texts {
            assert_eq!(redact(text), text);
            // A short user name must not eat paths or prose.
            for remote in ["https://me:pw@corp.com/a", "git@github.com:acme/notes.git"] {
                assert_eq!(redact_remote(text, remote), text, "{remote}");
            }
        }
    }

    #[test]
    fn an_address_is_shown_without_its_login() {
        check(
            &[
                (
                    "https://TOKEN@github.com/a/b.git",
                    "https://github.com/a/b.git",
                ),
                ("https://me:pa ss@h.com/a", "https://h.com/a"),
                ("TOKEN:x@github.com/a/b", "github.com/a/b"),
                ("TOKEN@github.com/a/b", "github.com/a/b"),
                ("me:TOKEN@github.com:a/b", "github.com:a/b"),
                ("me:p/TOKEN@github.com/a/b", "github.com/a/b"),
                ("m.e:p/TOKEN@github.com/a/b", "github.com/a/b"),
                ("git@github.com:TOKEN@github.com/a", "github.com/a"),
                ("[TOKEN@h.com:22]:a/b", "h.com:22]:a/b"),
                ("https:/TOKEN@github.com/a/b", "github.com/a/b"),
                ("https:TOKEN@github.com/a/b", "github.com/a/b"),
                ("//TOKEN@github.com/a/b", "github.com/a/b"),
                ("me@h.com:a/b", "h.com:a/b"),
                ("TOKEN:a/b", ":a/b"),
                ("TOKEN", ""),
            ],
            redact_address,
        );
        for same in [
            "git@github.com:acme/notes.git",
            "[git@github.com:22]:acme/notes.git",
            "git@github.com:acme/notes@v2",
            "github.com:acme/notes@v2",
            "https://github.com/acme/notes@v2",
            "work-laptop:acme/notes",
            "/srv/me@corp.com/notes.git",
            "../me@corp.com/notes.git",
            r"C:\Users\me@corp.com\notes",
            "",
        ] {
            assert_eq!(redact_address(same), same);
        }
    }

    #[test]
    fn a_secret_of_a_remote_is_hidden_wherever_it_is_repeated() {
        let lower = TOKEN.to_lowercase();
        let long = format!("{TOKEN}{}", "x".repeat(5000));
        for (remote, text, expected) in [
            // ssh takes a token for the host, and prints it in lower case.
            (
                "TOKEN:x@github.com/a/b",
                "Could not resolve hostname LOWER: unknown",
                "Could not resolve hostname ***: unknown",
            ),
            (
                "TOKEN:a/b",
                "no host LOWER: 'TOKEN:a/b'",
                "no host ***: '***:a/b'",
            ),
            (
                "TOKEN@github.com/a/b",
                "'TOKEN@github.com/a/b' does not appear",
                "'***@github.com/a/b' does not appear",
            ),
            (
                "https://TOKEN@h.com/a",
                "unable to access 'https://TOKEN@h.com/a/': no",
                "unable to access 'https://h.com/a/': no",
            ),
            // Beside a `/` or `\`, too.
            (
                "ssh://corp%5Cjon:TOKEN@h.com/a",
                r"corp\\jon:TOKEN@h.com: Permission denied",
                r"corp\\jon:***@h.com: Permission denied",
            ),
            (
                "TOKEN@h.com:a",
                "ControlPath too long ('/Users/me/.ssh/cm-TOKEN@h.com:22' >= 104 bytes)",
                "ControlPath too long ('/Users/me/.ssh/cm-***@h.com:22' >= 104 bytes)",
            ),
            (
                "https://me:TOKEN@h.com/a",
                r"'/x/TOKEN/n' C:\TOKEN\n TOKENs/TOKEN",
                r"'/x/***/n' C:\***\n ***/***",
            ),
            // Git cuts long messages.
            ("LONG@h.com/a", "fatal: 'CUT", "fatal: '***"),
            // All of a password, whatever it holds.
            (
                "ssh://me:0123456789abcdef%40s%2Fe%5Cc%3Ar,t@h.com/a",
                r"me:0123456789abcdef@s/e\\c:r,t@h.com: no",
                "me:***@h.com: no",
            ),
            (
                r"ssh://me:0123\56789abcdefgh@h.com/a",
                r"me:0123\\56789abcdefgh@h.com: no",
                "me:***@h.com: no",
            ),
            (
                "https://me:p /TOKEN@h.com/a",
                "no 'https://me:p /TOKEN@h.com/a/'",
                "no 'https://h.com/a/'",
            ),
            // Git drops only the part before the first `@`.
            (
                "me:p@ssTOKEN@h.com:a",
                "To ssTOKEN@h.com:a",
                "To ***@h.com:a",
            ),
            (
                "https://me:p@s/pw@h.com/a",
                "no 'https://s/pw@h.com/a/'",
                "no 'https://h.com/a/'",
            ),
            // A short password only as part of an address.
            (
                "ssh://m%40e:pw%21@h.com/a",
                "m@e:pw!@h.com: no",
                "m@e:***@h.com: no",
            ),
            (
                "https://me:pa ss@h.com/a",
                "no 'https://me:pa ss@h.com/a/'",
                "no 'https://h.com/a/'",
            ),
            (
                "me:main@h.com:a",
                "main -> main, me:MAIN@h.com, /x/main@h.com",
                "main -> main, me:***@h.com, /x/main@h.com",
            ),
        ] {
            let fill = |text: &str| {
                text.replace("TOKEN", TOKEN)
                    .replace("LOWER", &lower)
                    .replace("LONG", &long)
                    .replace("CUT", &long[..4000])
            };
            assert_eq!(redact_remote(&fill(text), &fill(remote)), expected);
        }
    }

    #[test]
    fn a_user_name_is_not_a_secret() {
        for (remote, text) in [
            // Azure DevOps puts the organization there.
            (
                "https://contoso-project-2024@dev.azure.com/contoso-project-2024/n",
                "no 'https://dev.azure.com/contoso-project-2024/n/': Unable to create \
                 '/x/contoso-project-2024/contoso-project-docs/.git/index.lock': File exists",
            ),
            ("jon@nas:a", "jon@nas: Permission denied (publickey)."),
            (r"corp\jon@nas:a", r"corp\\jon@nas: Permission denied"),
            (
                "ssh://corp%5Cfirstnamelastname@nas/a",
                r"corp\\firstnamelastname@nas: Permission denied",
            ),
            ("me:TOKEN@h.com:a", "Could not resolve hostname me: tell me"),
            (
                "https://personal-access-token:TOKEN@h.com/a",
                "use a personal-access-token",
            ),
            (
                "http://firstname.lastname2@corp.com/a",
                "Unable to create '/x/GoogleDrive-firstname.lastname2@corp.com/My Drive/\
                 notes-firstname.lastname2/.git/index.lock': File exists. firstname.lastname2",
            ),
        ] {
            let remote = remote.replace("TOKEN", TOKEN);
            assert_eq!(redact_remote(text, &remote), text, "{remote}");
        }
    }
}
