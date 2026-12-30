//! Takes logins out of remote addresses before they are printed. Depends on no other module,
//! so `tests/notes_guard_test.rs` can use it too.

use regex_lite::{Captures, Regex, escape};

const LONGEST_HOST: usize = 255;
/// Shorter names can be ordinary words, so they are only hidden inside an address.
const LONG_ENOUGH_FOR_A_TOKEN: usize = 16;

/// `text` without the user part of its `scheme://` addresses.
pub fn redact(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme_end) = rest.find("://") {
        let (before, address) = rest.split_at(scheme_end + 3);
        shown.push_str(before);
        rest = &address[login_len(&address[..address_len(address)])..];
    }
    shown + rest
}

/// A remote address without its user part. A plain `git@` stays.
pub fn redact_address(address: &str) -> String {
    let (scheme, _, rest) = split_login(address);
    format!("{scheme}{rest}")
}

/// `redact` for what Git printed about `remote`, which can repeat its login in other forms.
pub fn redact_remote(text: &str, remote: &str) -> String {
    let (scheme, login, rest) = split_login(remote);
    let Some(login) = login.strip_suffix('@') else {
        // Without an `@`, the login is a token where ssh expects the host.
        return outside_paths(&redact(text), |text| {
            let shown = match rest {
                "" => text.to_string(),
                _ => text.replace(remote, &redact_address(remote)),
            };
            hide_token(&shown, login)
        });
    };
    let login = login.trim_start_matches('[');
    let host = rest.split(['/', ':', '?', '#', ']']).next();
    let host = escape(host.unwrap_or_default());

    // Git may drop only the part before the first `@`, and ssh gets the login decoded.
    let decoded = percent_decoded(login);
    let ends = [login, &decoded].into_iter().flat_map(|login| {
        std::iter::successors(Some(login), |end| Some(end.split_once(['@', ':', '/'])?.1))
    });
    let ends: Vec<_> = ends.filter(|end| !end.is_empty()).map(escape).collect();

    let mut shown = text.to_string();
    for end in &ends {
        shown = replace(&shown, &format!("(://){end}@({host})"), "");
    }
    outside_paths(&redact(&shown), |text| {
        let mut shown = text.to_string();
        for end in &ends {
            // Not after a `:`, where a longer login of another address ends the same.
            let found = format!(r"(^|[^\w.\-/\\:@]){end}@({host})");
            shown = replace(&shown, &found, "");
        }
        // Without a scheme, ssh takes what is before the first colon for the host.
        if let Some((taken_for_host, _)) = login.split_once(':')
            && scheme.is_empty()
        {
            let name = escape(taken_for_host);
            let found = format!(r"(\bhost(?:name)? '?){name}([:\s']|$)");
            shown = replace(&shown, &found, "***");
        }
        let parts = login.split(['@', ':', '/']);
        parts.fold(shown, |shown, part| hide_token(&shown, part))
    })
}

/// Hides `token` where it stands alone, unless it is short enough for an ordinary word.
fn hide_token(text: &str, token: &str) -> String {
    // Only its start, because Git cuts long messages.
    let start: String = token.chars().take(LONG_ENOUGH_FOR_A_TOKEN).collect();
    if start.chars().count() < LONG_ENOUGH_FOR_A_TOKEN {
        return text.to_string();
    }
    let word_in_a_path = r#"[^\s'"]*[/\\][^\s'"]*"#;
    let start = escape(&start);
    let found = Regex::new(&format!(r#"(?i)({word_in_a_path})|{start}[^\s'":,;)]*"#));
    let shown = |found: &Captures| found.get(1).map_or("***", |path| path.as_str()).to_string();
    found.map_or_else(
        |_| text.to_string(),
        |found| found.replace_all(text, shown).into_owned(),
    )
}

/// Changes only what isn't an absolute or `./` path; in quotes, one can hold spaces.
fn outside_paths(text: &str, change: impl Fn(&str) -> String) -> String {
    let start = r"(?:~|\.{1,2}|\w:)?[/\\][^/]";
    let Ok(paths) = Regex::new(&format!(
        r#"\B'{start}(?:[^'\n]|\b'\b)*'\B|\B"{start}[^"\n]*"|(?:^|[^\w:/\\.\-]){start}[^\s'"]*"#
    )) else {
        return change(text);
    };
    let mut shown = String::with_capacity(text.len());
    let mut done = 0;
    for path in paths.find_iter(text) {
        shown += &change(&text[done..path.start()]);
        shown += path.as_str();
        done = path.end();
    }
    shown + &change(&text[done..])
}

/// Puts `hidden` between the two groups of `found`, in any case because ssh prints hosts in lower.
fn replace(text: &str, found: &str, hidden: &str) -> String {
    let Ok(found) = Regex::new(&format!("(?i){found}")) else {
        return text.to_string();
    };
    let shown = |found: &Captures| format!("{}{hidden}{}", &found[1], &found[2]);
    found.replace_all(text, shown).into_owned()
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
        let is_token = host.len() >= LONG_ENOUGH_FOR_A_TOKEN
            && !host.contains('.')
            && host.contains(|c: char| c.is_ascii_digit());
        return if is_token { host.len() } else { 0 };
    };
    let after = address[at + 1..].split(['/', ':']).next();
    let names_a_host = after.is_some_and(|after| after.contains('.'));
    if host.contains('.') && !names_a_host {
        return 0;
    }
    at + 1
}

/// How far the address at the start of `text` goes.
fn address_len(text: &str) -> usize {
    let mut characters = text.char_indices().peekable();
    while let Some((at, character)) = characters.next() {
        let ends = match character {
            // Inside a password, more of it follows.
            '\'' | '"' | '`' => !characters
                .peek()
                .is_some_and(|(_, next)| next.is_alphanumeric() || *next == '@'),
            '<' | '>' => true,
            _ => character.is_whitespace(),
        };
        if ends {
            return at;
        }
    }
    text.len()
}

fn percent_decoded(text: &str) -> String {
    let mut parts = text.split('%');
    let mut bytes = parts.next().unwrap_or_default().as_bytes().to_vec();
    for part in parts {
        let code = part.get(..2);
        match code.and_then(|code| u8::from_str_radix(code, 16).ok()) {
            Some(byte) => {
                bytes.push(byte);
                bytes.extend(&part.as_bytes()[2..]);
            }
            None => {
                bytes.push(b'%');
                bytes.extend(part.as_bytes());
            }
        }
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
    fn what_git_and_ssh_repeat_of_a_remote_is_hidden() {
        let lower = TOKEN.to_lowercase();
        let long = format!("{TOKEN}{}", "x".repeat(5000));
        for (remote, text, expected) in [
            (
                "TOKEN:x@github.com/a/b",
                format!("ssh: Could not resolve hostname {lower}: unknown"),
                "ssh: Could not resolve hostname ***: unknown",
            ),
            (
                "me:TOKEN@github.com/a/b",
                "ssh: Could not resolve hostname me: tell me".to_string(),
                "ssh: Could not resolve hostname ***: tell me",
            ),
            (
                "me:TOKEN@github.com/a/b",
                format!("no '{TOKEN}@github.com/a/b.git' here"),
                "no 'github.com/a/b.git' here",
            ),
            (
                "TOKEN@github.com/a/b",
                format!("fatal: '{TOKEN}@github.com/a/b' does not appear"),
                "fatal: 'github.com/a/b' does not appear",
            ),
            (
                "me@github.com:a/b",
                "me@github.com: Permission denied (publickey).".to_string(),
                "github.com: Permission denied (publickey).",
            ),
            (
                "ssh://me:TOKEN@h.com/a",
                format!("me:{TOKEN}@h.com: Permission denied"),
                "h.com: Permission denied",
            ),
            (
                "ssh://m%40e:pw%21@h.com/a",
                "m@e:pw!@h.com: Permission denied".to_string(),
                "h.com: Permission denied",
            ),
            (
                "https://me:p@s/pw@h.com/a",
                "no 'https://s/pw@h.com/a/'".to_string(),
                "no 'https://h.com/a/'",
            ),
            (
                "https://me:pa ss@h.com/a",
                "no 'https://me:pa ss@h.com/a/'".to_string(),
                "no 'https://h.com/a/'",
            ),
            (
                "https://TOKEN@h.com/a",
                format!("Server auth using Basic with user '{TOKEN}'"),
                "Server auth using Basic with user '***'",
            ),
            (
                "LONG@h.com/a",
                format!("fatal: '{}", &long[..4000]),
                "fatal: '***",
            ),
            (
                "https://me@corp.com/a",
                "Unable to create '/Users/me@corp.com/.git/index.lock': File exists".into(),
                "Unable to create '/Users/me@corp.com/.git/index.lock': File exists",
            ),
            (
                "http://firstname.lastname@corp.com/a",
                "Unable to create '/Users/f/GoogleDrive-firstname.lastname@corp.com/My Drive/\
                 notes-firstname.lastname/.git/index.lock': File exists"
                    .into(),
                "Unable to create '/Users/f/GoogleDrive-firstname.lastname@corp.com/My Drive/\
                 notes-firstname.lastname/.git/index.lock': File exists",
            ),
            (
                "firstname.lastname@corp.com:a/b",
                "no '/x/My firstname.lastname (firstname.lastname@corp.com)/n', \
                 \"C:\\a firstname.lastname@corp.com\", /x/firstname.lastname.md or \
                 C:\\a\\firstname.lastname, firstname.lastname"
                    .into(),
                "no '/x/My firstname.lastname (firstname.lastname@corp.com)/n', \
                 \"C:\\a firstname.lastname@corp.com\", /x/firstname.lastname.md or \
                 C:\\a\\firstname.lastname, ***",
            ),
            (
                "me:TOKEN@h.com:a",
                "can't find '/x/host me/n', isn't on host me".into(),
                "can't find '/x/host me/n', isn't on host ***",
            ),
            (
                "ssh://me:TOKEN@h.com/a",
                format!("can't read '/x/a b'; me:{TOKEN}@h.com: isn't /known"),
                "can't read '/x/a b'; h.com: isn't /known",
            ),
            // The rest of a longer login is left to the address it came from.
            (
                "https://TOKEN@h.com/a",
                "me:x@h.com: Permission denied".to_string(),
                "me:x@h.com: Permission denied",
            ),
            (
                "https://me:p /TOKEN@h.com/a",
                format!("no 'https://me:p /{TOKEN}@h.com/a/'"),
                "no 'https://h.com/a/'",
            ),
            (
                "TOKEN:a/b",
                format!("no host {lower}: '{TOKEN}:a/b'"),
                "no host ***: ':a/b'",
            ),
            (
                "https://firstname.lastname@h.com/a",
                "Unable to create '/Users/firstname.lastname/.git/index.lock': File exists".into(),
                "Unable to create '/Users/firstname.lastname/.git/index.lock': File exists",
            ),
        ] {
            let remote = remote.replace("TOKEN", TOKEN).replace("LONG", &long);
            assert_eq!(redact_remote(&text, &remote), expected);
        }
    }
}
