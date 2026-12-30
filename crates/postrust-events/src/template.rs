//! `{{NAME}}` in a webhook's URL or a header's value, standing for the
//! environment variable `NAME`. Hasura exports a webhook taken from the
//! environment this way.
//!
//! Read as the rest of Postrust reads one (input checks and actions): spaces
//! around the name do not count, what a variable holds is put in as it is and
//! not looked at for more templates, and a `{{` that is never closed is an
//! error. Hasura takes the spaces for part of the name, and sends an unclosed
//! one as it is written.
//!
//! What is filled in may be a credential. So it goes nowhere but into the
//! request: what is stored and serialized is the text as written, and errors
//! name the variable.

/// A part of a text with templates in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Piece<'a> {
    Text(&'a str),
    /// The name of an environment variable.
    Variable(&'a str),
}

/// Take `written` apart. The error does not repeat it: it may have a credential
/// written out beside the templates.
pub(crate) fn parse(written: &str) -> Result<Vec<Piece<'_>>, &'static str> {
    let mut pieces = Vec::new();
    let mut rest = written;
    while let Some((before, after)) = rest.split_once("{{") {
        let (name, after) = after
            .split_once("}}")
            .ok_or("it has a \"{{\" that is never closed")?;
        let name = name.trim();
        if name.is_empty() {
            return Err("it has a {{...}} template that names no variable");
        }
        if !before.is_empty() {
            pieces.push(Piece::Text(before));
        }
        pieces.push(Piece::Variable(name));
        rest = after;
    }
    if !rest.is_empty() {
        pieces.push(Piece::Text(rest));
    }
    Ok(pieces)
}

/// The variables `written` names. None if it cannot be read, since it is then
/// not filled in either.
pub(crate) fn variables(written: &str) -> impl Iterator<Item = &str> {
    parse(written)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|piece| match piece {
            Piece::Variable(name) => Some(name),
            Piece::Text(_) => None,
        })
}

/// Put it back together with what `variable` finds for each name. The first one
/// it does not find ends it, so that nothing is ever half filled in.
pub(crate) fn fill<E>(
    pieces: &[Piece<'_>],
    mut variable: impl FnMut(&str) -> Result<String, E>,
) -> Result<String, E> {
    let mut filled = String::new();
    for piece in pieces {
        match piece {
            Piece::Text(text) => filled.push_str(text),
            Piece::Variable(name) => filled.push_str(&variable(name)?),
        }
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn filled(written: &str) -> Result<String, String> {
        let pieces = parse(written).map_err(str::to_string)?;
        fill(&pieces, |name| match name {
            "HOST" => Ok("example.com".to_string()),
            "PORT" => Ok("8080".to_string()),
            "EMPTY" => Ok(String::new()),
            "NESTED" => Ok("{{HOST}}".to_string()),
            missing => Err(format!("no {missing}")),
        })
    }

    #[test]
    fn variables_are_put_in_wherever_they_are() {
        for (written, expected) in [
            ("", ""),
            ("http://a/b", "http://a/b"),
            ("{{HOST}}", "example.com"),
            ("http://{{HOST}}:{{ PORT }}/a", "http://example.com:8080/a"),
            ("{{HOST}}{{PORT}}", "example.com8080"),
            ("a{{EMPTY}}b", "ab"),
            // What a variable holds is not a template.
            ("{{NESTED}}", "{{HOST}}"),
            // Neither opens one.
            ("{HOST} }}", "{HOST} }}"),
        ] {
            assert_eq!(filled(written), Ok(expected.to_string()), "{written}");
        }
    }

    #[test]
    fn a_missing_variable_ends_it() {
        assert_eq!(filled("http://{{HOST}}/{{A}}/{{B}}"), Err("no A".into()));
        // Names are what they are, case included.
        assert_eq!(filled("{{host}}"), Err("no host".into()));
    }

    #[test]
    fn what_is_not_a_template_is_refused_without_repeating_it() {
        for written in [
            "SECRET{{",
            "SECRET{{HOST}",
            "{{HOST}}{{SECRET",
            "SECRET{{ }}",
        ] {
            let refused = parse(written).unwrap_err();
            assert!(!refused.contains("SECRET"), "{refused}");
            assert_eq!(variables(written).count(), 0);
        }
    }

    #[test]
    fn the_variables_named_are_found() {
        let named: Vec<&str> = variables("{{ A }}/{{B}}?{{A}}").collect();
        assert_eq!(named, ["A", "B", "A"]);
        assert_eq!(variables("plain").count(), 0);
    }
}
