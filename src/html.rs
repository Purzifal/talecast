//! A small, forgiving reader for the HTML and XML found inside books.

pub enum Token<'a> {
    Open { name: &'a str, attributes: &'a str, closed: bool },
    Close(&'a str),
    Text(&'a str),
}

pub fn tokens(source: &str) -> impl Iterator<Item = Token<'_>> {
    let mut rest = source;
    std::iter::from_fn(move || {
        loop {
            if rest.is_empty() {
                return None;
            }
            if !rest.starts_with('<') {
                let end = rest.find('<').unwrap_or(rest.len());
                let (text, after) = rest.split_at(end);
                rest = after;
                return Some(Token::Text(text));
            }
            // Comments and declarations hold nothing to read.
            let skip = |mark: &str| rest.find(mark).map_or(rest.len(), |at| at + mark.len());
            if rest.starts_with("<!--") {
                rest = &rest[skip("-->")..];
                continue;
            }
            if rest.starts_with("<!") || rest.starts_with("<?") {
                rest = &rest[skip(">")..];
                continue;
            }
            let tag = &rest[1..tag_end(rest)];
            rest = rest.get(tag.len() + 2..).unwrap_or("");
            if let Some(name) = tag.strip_prefix('/') {
                return Some(Token::Close(local(name.trim())));
            }
            let closed = tag.ends_with('/');
            let tag = tag.trim_end_matches('/');
            let end = tag.find(char::is_whitespace).unwrap_or(tag.len());
            return Some(Token::Open { name: local(&tag[..end]), attributes: &tag[end..], closed });
        }
    })
}

/// Finds the ">" that ends a tag, ignoring any inside quotes.
fn tag_end(source: &str) -> usize {
    let mut quote = None;
    for (at, c) in source.char_indices() {
        match (quote, c) {
            (None, '>') => return at,
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if q == c => quote = None,
            _ => {}
        }
    }
    source.len()
}

/// Drops prefixes, so that "dc:title" is simply "title".
fn local(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

pub fn attribute(attributes: &str, wanted: &str) -> Option<String> {
    let mut rest = attributes;
    while let Some(equals) = rest.find('=') {
        let name = rest[..equals].trim();
        let after = rest[equals + 1..].trim_start();
        let quote = after.chars().next()?;
        let (value, next) = if quote == '"' || quote == '\'' {
            let end = after[1..].find(quote)? + 1;
            (&after[1..end], &after[end + 1..])
        } else {
            let end = after.find(char::is_whitespace).unwrap_or(after.len());
            after.split_at(end)
        };
        if name.rsplit(char::is_whitespace).next() == Some(wanted) {
            return Some(decode(value));
        }
        rest = next;
    }
    None
}

/// Turns codes such as &amp; and &#8217; into the characters they stand for.
pub fn decode(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        result.push_str(&rest[..start]);
        rest = &rest[start..];
        let found =
            rest.find(';').filter(|end| *end < 12).and_then(|end| Some((end, entity(&rest[1..end])?)));
        match found {
            Some((end, character)) => {
                result.push(character);
                rest = &rest[end + 1..];
            }
            None => {
                result.push('&');
                rest = &rest[1..];
            }
        }
    }
    result.push_str(rest);
    result
}

fn entity(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return char::from_u32(code);
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "ndash" => '–',
        "mdash" => '—',
        "hellip" => '…',
        "pound" => '£',
        "euro" => '€',
        "copy" => '©',
        "deg" => '°',
        "eacute" => 'é',
        "egrave" => 'è',
        "ecirc" => 'ê',
        "aacute" => 'á',
        "agrave" => 'à',
        "acirc" => 'â',
        "auml" => 'ä',
        "ouml" => 'ö',
        "uuml" => 'ü',
        "ccedil" => 'ç',
        "ntilde" => 'ñ',
        "iuml" => 'ï',
        "aelig" => 'æ',
        "oelig" => 'œ',
        "shy" => '\u{ad}',
        _ => return None,
    })
}
