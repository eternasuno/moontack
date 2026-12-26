use crate::config::{Decision, Shell};
use crate::{CommandScope, Grant, Grants, Policy, Request, ShellAccess, Verdict};
use tree_sitter::{Node, Parser};

#[derive(Debug)]
enum Pattern {
    Exact(String),
    Words(String),
    Prefix(String),
}

fn patterns(key: &str, entries: Vec<String>) -> Result<Vec<Pattern>, String> {
    entries
        .into_iter()
        .map(|entry| {
            let Some(prefix) = entry.strip_suffix('*') else {
                if entry.contains('*') {
                    return Err(format!("shell.{key}: invalid wildcard in {entry}"));
                }

                return Ok(Pattern::Exact(entry));
            };

            if prefix.contains('*') {
                return Err(format!("shell.{key}: invalid wildcard in {entry}"));
            }

            Ok(match prefix.strip_suffix(' ') {
                Some(words) => Pattern::Words(words.into()),
                None => Pattern::Prefix(prefix.into()),
            })
        })
        .collect()
}

fn words_match(words: &str, text: &str) -> bool {
    text.strip_prefix(words)
        .is_some_and(|tail| tail.is_empty() || tail.starts_with(' '))
}

fn hits(patterns: &[Pattern], text: &str) -> bool {
    patterns.iter().any(|pattern| match pattern {
        Pattern::Exact(value) => text == value,
        Pattern::Words(words) => words_match(words, text),
        Pattern::Prefix(prefix) => text.starts_with(prefix),
    })
}

#[derive(Debug)]
pub(crate) struct Rules {
    allow: Vec<Pattern>,
    network: Vec<Pattern>,
    full: Vec<Pattern>,
    ask: Vec<Pattern>,
    deny: Vec<Pattern>,
    default: Decision,
}

impl Rules {
    pub(crate) fn new(shell: Shell) -> Result<Self, String> {
        Ok(Self {
            allow: patterns("allow", shell.allow)?,
            network: patterns("network", shell.network)?,
            full: patterns("full", shell.full)?,
            ask: patterns("ask", shell.ask)?,
            deny: patterns("deny", shell.deny)?,
            default: shell.default,
        })
    }
}

fn unescaped(text: &str) -> String {
    let mut result = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            result.push(c);
        } else if chars.next() != Some('\n') {
            result.push(' ');
        }
    }

    result
}

fn substitution(text: &str) -> bool {
    ["$(", "`", "<(", ">("]
        .iter()
        .any(|marker| text.contains(marker))
}

fn heredoc_complex(node: Node<'_>, source: &str, text: &str) -> bool {
    if node
        .children(&mut node.walk())
        .any(|child| matches!(child.kind(), "pipeline" | "&&" | "||"))
    {
        return true;
    }

    let Some(header) = text
        .trim_start_matches(|c: char| c.is_ascii_digit())
        .strip_prefix("<<")
    else {
        return true;
    };
    let indented = header.starts_with('-');
    let header = header
        .strip_prefix('-')
        .unwrap_or(header)
        .trim_start_matches([' ', '\t']);
    let Some((word, body)) = header.split_once([' ', '\t', '\n']) else {
        return true;
    };
    let delimiter = match word.chars().next() {
        Some(quote @ ('\'' | '"')) => word.get(1..).and_then(|tail| tail.strip_suffix(quote)),
        Some('\\') => word.get(1..),
        _ => Some(word),
    };
    let Some(delimiter) = delimiter else {
        return true;
    };

    if delimiter.is_empty()
        || !delimiter
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || (delimiter == word && substitution(&unescaped(body)))
    {
        return true;
    }

    if source
        .get(node.end_byte()..)
        .is_none_or(|tail| !tail.is_empty() && !tail.starts_with('\n'))
    {
        return true;
    }

    let mut lines = body.split('\n').peekable();
    while let Some(line) = lines.next() {
        let line = if indented {
            line.trim_start_matches('\t')
        } else {
            line
        };
        if line == delimiter {
            return lines.peek().is_some();
        }
    }

    true
}

fn swallows_line(node: Node<'_>, source: &str) -> bool {
    let children: Vec<_> = node.children(&mut node.walk()).collect();
    if children
        .iter()
        .any(|child| child.kind() == "heredoc_redirect")
    {
        return false;
    }

    children.windows(2).any(|pair| {
        source
            .get(pair[0].end_byte()..pair[1].start_byte())
            .is_none_or(|gap| gap.replace("\\\n", "").contains('\n'))
    })
}

fn complex(root: Node<'_>, source: &str) -> bool {
    if root.has_error()
        || source.contains("\r\n")
        || source.contains("$\\\n")
        || source
            .split('$')
            .skip(1)
            .any(|tail| tail.trim_start_matches([' ', '\t']).starts_with('\n'))
        || source.contains("\\ #")
        || source.contains("\\\t#")
        || source.contains("\\\n#")
    {
        return true;
    }

    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let Some(text) = source.get(node.byte_range()) else {
            return true;
        };
        match node.kind() {
            "command_substitution"
            | "process_substitution"
            | "subshell"
            | "arithmetic_expansion"
            | "&>"
            | "&>>" => return true,
            "raw_string" => continue,
            "command" | "file_redirect" | "redirected_statement" if swallows_line(node, source) => {
                return true;
            }
            "word" if text.replace("\\\n", "").contains('\n') => return true,
            "comment" => {
                let before = &source.as_bytes()[..node.start_byte()];
                if !before.is_empty()
                    && (!matches!(before.last(), Some(b' ' | b'\t' | b'\n'))
                        || before.iter().rev().nth(1) == Some(&b'\\'))
                {
                    return true;
                }

                continue;
            }
            "heredoc_redirect" if heredoc_complex(node, source, text) => return true,
            "heredoc_body"
                if node.parent().is_some_and(|parent| {
                    parent.children(&mut parent.walk()).any(|child| {
                        child.kind() == "heredoc_start"
                            && source
                                .get(child.byte_range())
                                .is_some_and(|s| s.contains(['\'', '"', '\\']))
                    })
                }) =>
            {
                continue;
            }
            "ansi_c_string" => {
                if text
                    .get(2..)
                    .and_then(|s| s.strip_suffix('\''))
                    .is_none_or(|s| s.contains('\''))
                {
                    return true;
                }

                continue;
            }
            "expansion"
                if unescaped(text)
                    .contains([';', '&', '|', '<', '>', '(', ')', '`', '\'', '"', '\n']) =>
            {
                return true;
            }
            "regex" | "extglob_pattern"
                if node.parent().is_some_and(|p| p.kind() == "command")
                    || unescaped(text).contains(['\'', '"']) =>
            {
                return true;
            }
            _ => {}
        }

        if node.is_missing()
            || ((node.child_count() == 0
                || matches!(node.kind(), "string" | "heredoc_body" | "expansion"))
                && substitution(&unescaped(text)))
        {
            return true;
        }

        stack.extend(node.children(&mut node.walk()));
    }

    false
}

fn components(root: Node<'_>, source: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut stack = vec![(root, None)];
    while let Some((node, start)) = stack.pop() {
        let text = source.get(node.byte_range()).unwrap_or_default().trim();
        match node.kind() {
            "program" | "list" | "pipeline" | "redirected_statement" => {
                let index = stack.len();
                for child in node.named_children(&mut node.walk()) {
                    stack.push((child, Some(parts.len())));
                }

                stack[index..].reverse();
            }
            "comment" => {}
            "file_redirect" | "heredoc_redirect" | "herestring_redirect"
                if start.is_some_and(|i| parts.len() > i) =>
            {
                if let Some(last) = parts.last_mut() {
                    last.push(' ');
                    last.push_str(text);
                }
            }
            _ if !text.is_empty() => parts.push(text.to_owned()),
            _ => {}
        }
    }

    if parts.is_empty() {
        parts.push(source.trim().to_owned());
    }

    parts
}

fn parse(source: &str) -> (Vec<String>, bool) {
    let mut parser = Parser::new();
    if parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .is_ok()
        && let Some(tree) = parser.parse(source, None)
    {
        let root = tree.root_node();

        return (components(root, source), complex(root, source));
    }

    (vec![source.to_owned()], true)
}

fn scope(text: &str) -> CommandScope {
    if let Some(word) = text.split_whitespace().next()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:/@+-".contains(&b))
        && !matches!(
            word,
            "if" | "then"
                | "elif"
                | "else"
                | "fi"
                | "for"
                | "while"
                | "until"
                | "do"
                | "done"
                | "case"
                | "esac"
                | "select"
                | "function"
                | "time"
                | "in"
                | "coproc"
        )
        && words_match(word, text)
    {
        return CommandScope::Program(word.into());
    }

    CommandScope::Exact(text.into())
}

fn covers(granted: ShellAccess, requested: ShellAccess) -> bool {
    granted == requested || (granted == ShellAccess::Network && requested == ShellAccess::Sandboxed)
}

impl Policy {
    pub fn command(&self, grants: &Grants, text: &str, access: ShellAccess) -> Verdict {
        if text.trim().is_empty() || text.contains('\0') {
            return Verdict::Deny("Empty command or NUL byte".into());
        }

        let rules = &self.shell;
        let (parts, complex) = parse(text);
        if parts.iter().any(|part| hits(&rules.deny, part))
            || (complex && (hits(&rules.deny, text) || hits(&rules.deny, text.trim())))
        {
            return Verdict::Deny("Command matches shell.deny".into());
        }

        if grants.iter().any(|g| matches!(g, Grant::Command { text: exact, access: level } if exact == text && covers(*level, access))) {
            return Verdict::Allow;
        }

        let mut pending = Vec::new();
        let mut any_ask = false;
        let mut all_pending_ask = true;
        for part in parts {
            let ask = hits(&rules.ask, &part);
            any_ask |= ask;
            let configured = hits(&rules.full, &part)
                || (access != ShellAccess::Full && hits(&rules.network, &part))
                || (access == ShellAccess::Sandboxed && hits(&rules.allow, &part));
            let granted = grants.iter().any(|grant| match grant {
                Grant::Components {
                    scopes,
                    access: level,
                } if covers(*level, access) && access != ShellAccess::Full => {
                    scopes.iter().any(|s| match s {
                        CommandScope::Program(word) => !ask && words_match(word, &part),
                        CommandScope::Exact(value) => *value == part,
                    })
                }
                _ => false,
            });
            if !complex && (granted || (configured && !ask)) {
                continue;
            }

            all_pending_ask &= ask;
            pending.push(if ask {
                CommandScope::Exact(part)
            } else {
                scope(&part)
            });
        }

        if pending.is_empty()
            || (!complex
                && !any_ask
                && access == ShellAccess::Sandboxed
                && rules.default == Decision::Allow)
        {
            return Verdict::Allow;
        }

        if rules.default == Decision::Deny && !all_pending_ask {
            return Verdict::Deny("Command denied by shell.default".into());
        }

        let grant = if complex || access == ShellAccess::Full {
            Grant::Command {
                text: text.into(),
                access,
            }
        } else {
            Grant::Components {
                scopes: pending,
                access,
            }
        };
        Verdict::Ask(Request {
            target: text.into(),
            grant,
        })
    }
}
