//! The chat's own words — abbreviations, nicknames, who a handle is — as the
//! account holder explained them, handed to the model with what it reads.
//!
//! ReVision's `{{facts}}` block, for the same reason: without it Gemma reads
//! "KZM" as an election and turns a nickname into a title. Only the words
//! that occur in the text being read are sent, so a long list costs a call
//! nothing it does not use. Matching folds Cyrillic to Latin and ignores
//! case and diacritics, since a chat writes "ССД", "SSD" and "ssd" alike.

/// One word and what it means, as written in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    pub term: String,
    pub means: String,
}

/// `TERM = what it means` per line; `#` starts a comment; a line without `=`
/// is dropped, never raised — the file is hand-written.
pub fn parse(text: &str) -> Vec<Word> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let (term, means) = l.split_once('=')?;
            let (term, means) = (term.trim(), means.trim());
            (!term.is_empty() && !means.is_empty()).then(|| Word {
                term: term.to_string(),
                means: means.to_string(),
            })
        })
        .collect()
}

/// The words of `list` that occur in `text`, as the paragraph a prompt ends
/// with; empty when none do.
pub fn block(list: &[Word], text: &str) -> String {
    if list.is_empty() {
        return String::new();
    }
    let hay = format!(" {} ", fold(text));
    let mut seen = std::collections::HashSet::new();
    let used: Vec<String> = list
        .iter()
        .filter(|w| {
            let needle = fold(&w.term).trim().to_string();
            // The first list to define a word wins: the chat's own before ReVision's.
            !needle.is_empty() && hay.contains(&format!(" {needle} ")) && seen.insert(needle)
        })
        .map(|w| format!("- {} = {}", w.term, w.means))
        .collect();
    if used.is_empty() {
        return String::new();
    }
    format!(
        "\n\nWords used in this chat, as its owner explained them — take them as true, \
         and use the meaning, not a guess:\n{}",
        used.join("\n")
    )
}

/// Lower case, Latin script, no diacritics, and every run of anything that is
/// not a letter or digit one space — so a word is found between spaces.
fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars().flat_map(char::to_lowercase) {
        if let Some(l) = latin(c) {
            out.push_str(l);
            space = false;
        } else if c.is_alphanumeric() {
            out.push(c);
            space = false;
        } else if !space {
            out.push(' ');
            space = true;
        }
    }
    out
}

/// A lower-case Serbian letter in Latin with no diacritics; `None` for any
/// other character, which stays as it is.
fn latin(c: char) -> Option<&'static str> {
    Some(match c {
        'а' => "a",
        'б' => "b",
        'в' => "v",
        'г' => "g",
        'д' => "d",
        'ђ' | 'đ' => "dj",
        'е' => "e",
        'ж' | 'з' | 'ž' => "z",
        'и' => "i",
        'ј' => "j",
        'к' => "k",
        'л' => "l",
        'љ' => "lj",
        'м' => "m",
        'н' => "n",
        'њ' => "nj",
        'о' => "o",
        'п' => "p",
        'р' => "r",
        'с' | 'ш' | 'š' => "s",
        'т' => "t",
        'ћ' | 'ц' | 'ч' | 'č' | 'ć' => "c",
        'у' => "u",
        'ф' => "f",
        'х' => "h",
        'џ' => "dz",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_is_found_in_either_script_and_only_whole() {
        let list = parse("# comment\nSSD = Svesrpski sastanak delegata\nKZM = konferencija za medije\nbad line\nCMŠ = Centralni medijski štab");
        assert_eq!(list.len(), 3);
        let b = block(&list, "Ссд треба да гласа; ЦМШ zna.");
        assert!(b.contains("SSD = Svesrpski"));
        assert!(b.contains("CMŠ = Centralni"));
        assert!(!b.contains("KZM"));
        // Inside another word is not the word.
        assert!(block(&list, "kzmovanje").is_empty());
        assert!(block(&list, "sutra kzm!").contains("KZM"));
        // A word defined twice is said once, as the first list has it.
        let twice = [
            list[1].clone(),
            Word {
                term: "КЗМ".into(),
                means: "other".into(),
            },
        ];
        assert_eq!(block(&twice, "kzm").matches("KZM").count(), 1);
        assert!(!block(&twice, "kzm").contains("other"));
    }
}
