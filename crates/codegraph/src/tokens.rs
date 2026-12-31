//! The words of a node, kept as what the embedding needs of them.
//!
//! [`crate::embed_tokens_into`] turns a token into one vote: a dimension and a sign.
//! Both fit in a byte, so an ingest hashes each word where it stands in the source
//! instead of allocating a string for it.

use crate::{add_vote, fnv1a, fnv1a_finish, fnv1a_step, normalise, tokenize, EMBED_DIM, FNV_START};

const _: () = assert!(EMBED_DIM == 128, "a vote has 7 bits for the dimension");

/// One byte per token: the dimension, and the sign in the highest bit.
#[derive(Clone, Debug, Default)]
pub(crate) struct Tokens(Vec<u8>);

fn vote(hash: u64) -> u8 {
    (hash % EMBED_DIM as u64) as u8 | ((hash >> 63) as u8) << 7
}

impl Tokens {
    /// The tokens [`tokenize`] finds in `text`.
    pub(crate) fn of(text: &str) -> Self {
        let mut tokens = Self::default();
        tokens.add(text);
        tokens
    }

    pub(crate) fn add(&mut self, text: &str) {
        if !text.is_ascii() {
            self.0.extend(tokenize(text).iter().map(|t| vote(fnv1a(t))));
            return;
        }
        let (mut hash, mut len) = (FNV_START, 0);
        // Whether an uppercase letter starts the next token.
        let mut splits_upper = false;
        for &b in text.as_bytes().iter().chain(b" ") {
            let in_word = b.is_ascii_alphanumeric();
            if !in_word || (splits_upper && b.is_ascii_uppercase()) {
                if len >= 2 {
                    self.0.push(vote(fnv1a_finish(hash)));
                }
                (hash, len) = (FNV_START, 0);
            }
            if in_word {
                hash = fnv1a_step(hash, b.to_ascii_lowercase());
                len += 1;
            }
            splits_upper = b.is_ascii_lowercase() || b.is_ascii_digit();
        }
    }

    /// Move the tokens of `other` here.
    pub(crate) fn append(&mut self, other: &mut Self) {
        self.0.append(&mut other.0);
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    /// What [`crate::embed_tokens_into`] gives for these tokens.
    pub(crate) fn embed_into(&self, out: &mut [f32]) {
        debug_assert_eq!(out.len(), EMBED_DIM);
        out.fill(0.0);
        for &v in &self.0 {
            add_vote(out, usize::from(v & 0x7f), v >> 7 == 1);
        }
        normalise(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_same(text: &str) {
        let (mut fast, mut slow) = ([0.0; EMBED_DIM], [0.0; EMBED_DIM]);
        let tokens = Tokens::of(text);
        let words = tokenize(text);
        let votes: Vec<u8> = words.iter().map(|t| vote(fnv1a(t))).collect();
        assert_eq!(tokens.0, votes, "{text:?}");
        tokens.embed_into(&mut fast);
        crate::embed_tokens_into(&words, &mut slow);
        assert_eq!(fast, slow, "{text:?}");
    }

    #[test]
    fn tokens_embed_like_the_strings_of_tokenize() {
        let alphabet = b"aZ9_ .Bz";
        for n in 0..8usize.pow(5) {
            let text: String = (0..5)
                .map(|i| char::from(alphabet[n / 8usize.pow(i) % 8]))
                .collect();
            assert_same(&text);
        }
        for text in [
            "",
            "parseHTTP_v2(x)",
            "getÉtat HTTPServer2X",
            "tên biến = Đếm_2",
        ] {
            assert_same(text);
        }
    }
}
