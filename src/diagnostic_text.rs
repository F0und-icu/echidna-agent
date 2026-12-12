//! Pure control-character projection shared by diagnostics and terminal views.

pub(crate) fn escaped_text(text: &str) -> String {
    let mut rendered = String::with_capacity(text.len());
    push_escaped(&mut rendered, text);
    rendered
}

fn needs_escape(character: char) -> bool {
    character.is_control() && !matches!(character, '\n' | '\t')
}

pub(crate) fn push_escaped(rendered: &mut String, text: &str) {
    let mut start = 0;
    for (at, character) in text.char_indices() {
        if needs_escape(character) {
            rendered.push_str(&text[start..at]);
            rendered.extend(character.escape_default());
            start = at + character.len_utf8();
        }
    }
    rendered.push_str(&text[start..]);
}

pub(crate) fn escape_character(character: char, mut emit: impl FnMut(char)) {
    if needs_escape(character) {
        character.escape_default().for_each(emit);
    } else {
        emit(character);
    }
}
