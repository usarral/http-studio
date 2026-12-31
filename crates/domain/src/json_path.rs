//! Walking a JSON document by path.
//!
//! A deliberately small subset of JSONPath: keys and array indices. It is what
//! reading one value out of a response takes; filters, wildcards and slices
//! select *several* values, and there is no single text to put in a header for
//! those.

use serde_json::Value;

/// Reads a `$.items[0].id` path into its segments.
///
/// Every client that chains requests this way writes the leading `$`, so it is
/// required: accepting a path without it would let someone write a file that
/// only works here.
///
/// # Errors
///
/// A readable reason when the path is malformed or uses a part of JSONPath that
/// is not supported.
pub fn parse(path: &str) -> Result<Vec<String>, String> {
    let mut rest = path
        .strip_prefix('$')
        .ok_or_else(|| format!("`{path}` has to start with `$`"))?;
    let mut segments = Vec::new();

    while !rest.is_empty() {
        let (segment, remaining) = if let Some(after) = rest.strip_prefix('.') {
            let end = after.find(['.', '[']).unwrap_or(after.len());
            (&after[..end], &after[end..])
        } else if let Some(after) = rest.strip_prefix('[') {
            bracketed(after).ok_or_else(|| {
                format!("`{path}` is not supported: only keys and array indices are")
            })?
        } else {
            return Err(format!("`{path}` is malformed at `{rest}`"));
        };

        // An empty segment is `..`, which searches at any depth, and `*` is
        // every child: both select several values.
        if segment.is_empty() || segment == "*" {
            return Err(format!(
                "`{path}` is not supported: only keys and array indices are"
            ));
        }

        segments.push(segment.to_owned());
        rest = remaining;
    }

    Ok(segments)
}

/// Reads `0]…`, `'key']…` or `"key"]…`, returning the segment and what follows.
fn bracketed(after: &str) -> Option<(&str, &str)> {
    for quote in ['\'', '"'] {
        if let Some(quoted) = after.strip_prefix(quote) {
            return quoted.split_once(&format!("{quote}]"));
        }
    }

    let (index, rest) = after.split_once(']')?;
    index
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then_some((index, rest))
}

/// Returns the value `segments` lead to.
///
/// # Errors
///
/// A readable reason naming how far the walk got, which is what tells a typo in
/// the path from a response that is not the expected one.
pub fn select<'a, S: AsRef<str>>(root: &'a Value, segments: &[S]) -> Result<&'a Value, String> {
    let mut current = root;
    let mut walked = String::new();

    for segment in segments.iter().map(AsRef::as_ref) {
        if !walked.is_empty() {
            walked.push('.');
        }
        walked.push_str(segment);

        current = match current {
            Value::Object(map) => map
                .get(segment)
                .ok_or_else(|| format!("there is no `{walked}` in the response"))?,
            Value::Array(items) => {
                let index: usize = segment.parse().map_err(|_| {
                    format!("`{walked}` indexes an array, but `{segment}` is not a number")
                })?;
                items
                    .get(index)
                    .ok_or_else(|| format!("`{walked}` is out of the array"))?
            }
            _ => {
                return Err(format!(
                    "`{walked}` cannot be walked: the value is neither object nor array"
                ));
            }
        };
    }

    Ok(current)
}

#[cfg(test)]
mod tests {
    // In tests, `unwrap` documents the expectation and its panic IS the failure.
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn reads_keys_and_indices_in_either_notation() {
        assert_eq!(parse("$").unwrap(), Vec::<String>::new());
        assert_eq!(
            parse("$.items[0].id").unwrap(),
            ["items", "0", "id"].map(str::to_owned)
        );
        assert_eq!(
            parse("$['a.b'][\"c]d\"]").unwrap(),
            ["a.b", "c]d"].map(str::to_owned),
            "quoting is what lets a key hold the separators"
        );
    }

    #[test]
    fn a_path_that_selects_several_values_is_refused() {
        for path in [
            "$..id",
            "$.items[*].id",
            "$.*",
            "$.items[?(@.id)]",
            "$.a[-1]",
        ] {
            let reason = parse(path).unwrap_err();
            assert!(reason.contains("not supported"), "{path}: {reason}");
        }
    }

    #[test]
    fn a_path_without_the_root_is_refused() {
        assert!(parse("token").unwrap_err().contains("start with `$`"));
    }

    #[test]
    fn an_unclosed_bracket_is_refused() {
        assert!(parse("$.items[0").is_err());
        assert!(parse("$['a").is_err());
    }
}
