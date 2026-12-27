//! What the drive's recorded md5 actually is.
//!
//! The `md5` field `api/list`/`api/filemetas` report is a **creation record, not a content digest**
//! (architecture invariant, live-confirmed 2026-11-27): an entry made from one 4 MiB block carries
//! the content digest, an entry made from several carries `md5(JSON.stringify(block_list))` — the
//! digest of the compact JSON array of block digests the uploading client submitted — and a share
//! save inherits the sharer's record. This module names which form a recorded value is, so a
//! mismatch reads as the expected creation record instead of an unexplained disagreement.
//!
//! The classification is a **report, never a gate**: length decides completeness on both faces.
//! Nothing here changes what the client accepts or refuses.

use md5::Digest;

/// Which form the drive's recorded md5 was recognized as.
///
/// A type rather than a string because both faces branch on it — the CLI's note names the form,
/// `--json` reports it — and a scripted caller can reason about it without parsing prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Md5Provenance {
    /// The recorded value is the digest of the file's bytes (single-block creation, or an instant
    /// rapidupload claim).
    Content,
    /// The recorded value is `md5(JSON.stringify(block_list))` over 4 MiB blocks — the chunked
    /// upload's creation record. Expected for every multi-block entry; says nothing about the
    /// bytes beyond that the drive stored the block set it was told to.
    BlockList,
    /// Neither known form: another client's block size, a scaled block size past 1024 blocks on
    /// the download side, or a value that is not a digest at all (the commit echo sometimes
    /// reports non-hex junk). Honest silence, not a guess.
    Unknown,
}

/// Name the form of a recorded md5, given the two candidate digests of the same bytes.
///
/// `None` when there is nothing to classify — no recorded value, or no content digest computed
/// (an untouched file is never hashed). Comparison is case-insensitive because hex digests are;
/// the content form wins over the block-list form, though only a hash collision could hold both.
pub fn classify(
    recorded: Option<&str>,
    content: Option<&str>,
    block_list: Option<&str>,
) -> Option<Md5Provenance> {
    let recorded = recorded?;
    let content = content?;
    if recorded.eq_ignore_ascii_case(content) {
        return Some(Md5Provenance::Content);
    }
    if block_list.is_some_and(|derived| recorded.eq_ignore_ascii_case(derived)) {
        return Some(Md5Provenance::BlockList);
    }
    Some(Md5Provenance::Unknown)
}

/// The md5 of the compact JSON array of block digests — `md5(JSON.stringify(block_list))`, the
/// value the drive records for a chunked entry.
///
/// The framing is exactly what `precreate`/`commit` send (`serde_json::to_string` of the digest
/// list: `["h0","h1"]`, no spaces, lowercase hex), so the prediction cannot drift from the request
/// the drive actually hashed.
pub fn block_list_digest(blocks: &[&str]) -> String {
    let mut hasher = BlockListDigest::new();
    for block in blocks {
        hasher.push(block);
    }
    hasher.finish()
}

/// Incremental hasher for the block-list JSON framing, so a download can derive the creation
/// record in the same read pass that hashes the content — one block digest at a time, constant
/// memory even for a multi-gigabyte file.
///
/// Pushing the same digests [`block_list_digest`] takes produces the same value by construction:
/// both spell the framing once, here.
pub struct BlockListDigest {
    hasher: md5::Md5,
    first: bool,
}

impl BlockListDigest {
    pub fn new() -> Self {
        let mut hasher = md5::Md5::new();
        hasher.update(b"[");
        Self {
            hasher,
            first: true,
        }
    }

    /// Account for one block's lowercase-hex digest, in order.
    pub fn push(&mut self, block_hex: &str) {
        if self.first {
            self.first = false;
        } else {
            self.hasher.update(b",");
        }
        self.hasher.update(b"\"");
        self.hasher.update(block_hex.as_bytes());
        self.hasher.update(b"\"");
    }

    /// Close the array and return the digest. An empty list hashes `[]` — a shape no commit is
    /// ever handed (an empty file is one block of no bytes), but the framing stays total.
    pub fn finish(mut self) -> String {
        self.hasher.update(b"]");
        hex(&self.hasher.finalize())
    }
}

impl Default for BlockListDigest {
    fn default() -> Self {
        Self::new()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn md5(bytes: &[u8]) -> String {
        let mut hasher = md5::Md5::new();
        hasher.update(bytes);
        hex(&hasher.finalize())
    }

    #[test]
    fn the_framing_is_exactly_what_the_commit_sends() {
        // The wire sends serde_json::to_string of the digest list; the prediction must hash the
        // same bytes, or a recognized creation record would read as unknown.
        for blocks in [
            vec!["8e73779a79488fa7727e9fd3c75c3dce"],
            vec![
                "8e73779a79488fa7727e9fd3c75c3dce",
                "c59ecc3e871d669a419df93e8c4d271e",
            ],
            vec![
                "7c95b1ca72ceff80c8073293411dcc34",
                "82ac84983557e5b5e0435002658b40bf",
                "4afc7ae4bcbe30234ca7956b57b140c0",
                "71cbcbc4e8ceb712caad982ff6356029",
            ],
        ] {
            let json = serde_json::to_string(&blocks).unwrap();
            assert_eq!(block_list_digest(&blocks), md5(json.as_bytes()));
        }
    }

    #[test]
    fn incremental_and_batch_agree_block_for_block() {
        let blocks = ["a".repeat(32), "b".repeat(32), "c".repeat(32)];
        let mut incremental = BlockListDigest::new();
        for block in &blocks {
            incremental.push(block);
        }
        let refs: Vec<&str> = blocks.iter().map(String::as_str).collect();
        assert_eq!(incremental.finish(), block_list_digest(&refs));
    }

    #[test]
    fn an_empty_list_hashes_the_empty_array() {
        assert_eq!(block_list_digest(&[]), md5(b"[]"));
    }

    #[test]
    fn the_live_confirmed_records_classify_as_block_list() {
        // Verbatim from the 2026-11-27 probes: the 5,372,669-byte PDF and the 14,158,443-byte
        // share-saved JPEG, whose recorded md5 the 4 MiB block-list derivation reproduced exactly.
        let pdf_content = "630536e7bd1dce9c1592f263567c458c";
        let pdf_recorded = "85dad52a4305b1a5acf6c86f62fe2be1";
        let pdf_blocks = [
            "8e73779a79488fa7727e9fd3c75c3dce",
            "c59ecc3e871d669a419df93e8c4d271e",
        ];
        assert_eq!(
            classify(
                Some(pdf_recorded),
                Some(pdf_content),
                Some(&block_list_digest(&pdf_blocks))
            ),
            Some(Md5Provenance::BlockList)
        );

        let jpeg_content = "8f64b18af09bc2d840212d57aca88bb0";
        let jpeg_recorded = "d09de50c84ae56a03469f750f1350335";
        let jpeg_blocks = [
            "7c95b1ca72ceff80c8073293411dcc34",
            "82ac84983557e5b5e0435002658b40bf",
            "4afc7ae4bcbe30234ca7956b57b140c0",
            "71cbcbc4e8ceb712caad982ff6356029",
        ];
        assert_eq!(
            classify(
                Some(jpeg_recorded),
                Some(jpeg_content),
                Some(&block_list_digest(&jpeg_blocks))
            ),
            Some(Md5Provenance::BlockList)
        );
    }

    #[test]
    fn nothing_recorded_or_nothing_hashed_is_no_classification() {
        assert_eq!(classify(None, Some("a"), Some("b")), None);
        assert_eq!(classify(Some("a"), None, Some("b")), None);
        assert_eq!(classify(None, None, None), None);
    }

    #[test]
    fn content_wins_and_case_does_not_matter() {
        let upper = "AB4D7C289AD910B7D2F8D42C0C88960A";
        assert_eq!(
            classify(Some(upper), Some("ab4d7c289ad910b7d2f8d42c0c88960a"), None),
            Some(Md5Provenance::Content)
        );
        // Both forms matching is only a collision; the content reading is the honest one.
        assert_eq!(
            classify(Some("x"), Some("x"), Some("x")),
            Some(Md5Provenance::Content)
        );
    }

    #[test]
    fn neither_form_is_unknown_not_a_guess() {
        assert_eq!(
            classify(
                Some("0a555ebe7s233e894f094690a7467aab"),
                Some("a"),
                Some("b")
            ),
            Some(Md5Provenance::Unknown)
        );
        assert_eq!(
            classify(Some("c"), Some("a"), None),
            Some(Md5Provenance::Unknown)
        );
    }

    #[test]
    fn the_json_labels_are_the_kebab_forms() {
        assert_eq!(
            serde_json::to_string(&Md5Provenance::BlockList).unwrap(),
            "\"block-list\""
        );
        assert_eq!(
            serde_json::to_string(&Md5Provenance::Content).unwrap(),
            "\"content\""
        );
        assert_eq!(
            serde_json::to_string(&Md5Provenance::Unknown).unwrap(),
            "\"unknown\""
        );
    }
}
