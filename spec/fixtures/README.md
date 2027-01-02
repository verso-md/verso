# Conformance cases

These files have cases for the parts of the [specification](../verso-spec.md) where every implementation has to get the same result. They are plain JSON, so they can be run from any language. The examples in Appendix A.1, A.2, A.3 and A.5 of the spec are among them, with an `id` like `appendix-a2/1`.

| File | Sections | A case gives you | You compare |
|------|----------|------------------|-------------|
| `canonicalization.json` | 3 | `inputHex` | the canonical bytes and their SHA-256, or that the input is refused |
| `revision-ids.json` | 4.1.1 | the fields of a revision | the preimage and the revision ID |
| `object-ids.json` | 4.4, 5.1.1 | the fields of a comment (`commentCases`), a suggestion (`suggestionCases`) or a contributor (`contributorCases`) | the preimage and the ID |
| `merge.json` | 8 | the base and two sides, with their revision IDs and times | the merged text and what was resolved |
| `merge-base.json` | 9 | a graph of revisions, and two of them | the merge base |
| `anchors.json` | 13.2 | a text and a range in it | the anchor |
| `reanchor.json` | 14 | an anchor and a new text | the new state and place; in `commitCases`, after each of several revisions; in `historyCases`, after several at once |
| `assets.json` | 23.3 | a text, the assets directories and the paths in `HEAD` | the paths it references |

## Running them

1. Read the file as UTF-8 JSON. `specVersion` is the format version the cases are for. `fixtureSetVersion` goes up when cases in that file change.
2. Go through every list of cases. Each case has an `id` that is unique in its file, the `section` it tests, and a `description` to show when it fails.
3. Compute the result from the input, and compare it with `expected`. In `commitCases` of `reanchor.json`, each revision has its own.

A field whose name ends in `HexUtf8` has the bytes of the field without that ending, as lowercase hex. Compare bytes, not strings: in some languages, strings that differ are equal, or change when they are read or printed. If the two fields differ after reading the file, the JSON parser or a tool changed the text.

A small runner in Python, for revision IDs:

```python
import hashlib, json

for case in json.load(open("spec/fixtures/revision-ids.json", encoding="utf-8"))["cases"]:
    preimage = my_preimage(case)  # bytes
    expected = case["expected"]
    assert preimage.hex() == expected["preimageHexUtf8"], case["id"]
    assert hashlib.sha256(preimage).hexdigest() == expected["revId"], case["id"]
```

`verso-core` runs the first five files in `crates/verso-core/tests/conformance_fixtures.rs`.

## Notes on the files

**`canonicalization.json`:** start from the bytes in `inputHex`. `input` is the same as a string, and is missing if the bytes aren't valid UTF-8. Those cases have `"error": "invalid-utf8"`: the input has to be refused, not repaired. Canonicalizing the expected content again must not change it.

**`revision-ids.json`:** `message` is as the user wrote it, before escaping, and `null` if there is none. `parents` and `assets` can be in any order, and the preimage has them sorted. `content` is already canonical. It is missing where the spec only gives its hash.

**`object-ids.json`:** `parentCommentId`, `anchor` and `agent` are `null` if there is none.

**`merge.json`:**
- Each `rev` is a made-up ID of 64 hex characters, not the hash of a revision. Where Appendix A.3 has `aaa` and `bbb`, the cases have 64 times `a` and 64 times `b`.
- Also run each case with the sides swapped, together with their `rev` and `createdAt`. The result has to be the same (Section 8.4).
- `expected.content` is the output of the merge. A merge revision stores its canonical form, which can differ.
- `expected.resolutions` counts the conflicts by the rule that resolved them (Sections 8.3.1 to 8.3.5). The spec only requires that `lww` is reported. The other counts help to find a mismatch.
- `autoResolve` is the setting from Section 8.3.6.
- `dependsOnDiff` is `true` in the cases where the spec allows more than one result, because there are several shortest diffs. It is missing in all others. `expected` is then the result of `verso-core`. An implementation with another result can still follow the spec, so a runner should skip these cases or only report a difference.
- The spec only guarantees the same result for canonical inputs (Section 8.4). The cases `no-final-newline/*`, those with an empty base, and `appendix-a3/4d` go beyond that, and follow the rules in Section 8. In `no-final-newline/words`, neither the base line nor the merged line has a newline. The case reads the end of Section 8.3.3 so that the rule still applies: only a merged line that loses the newline of the base line rules it out.
- The texts in `generatedCases` are too long to spell out. Each is a list of `runs` to join: `{"text": "last\n"}` is that text, and `{"prefix": "line ", "from": 0, "to": 3}` is `line 0\nline 1\nline 2\n`, so `to` is not included. `contentHash` is the SHA-256 of the whole text.

**`reanchor.json`:** in `historyCases`, `revisions` has the parents and the text of each revision, in an order where parents come first. `anchor` and `state` are what is stored before, and `expected` is what is stored once the annotation is re-anchored to `head` (Section 14.10). The annotation wasn't re-anchored to any of the revisions before. The IDs are made up.

**`merge-base.json`:** also run each case with `a` and `b` swapped. `lcas` has all candidates (Section 9.2), sorted, and `mergeBase` is the one to take, or `null` if there is none. With `"error": "missing-revision"`, a revision that `a` or `b` descends from isn't in `revisions`, and the computation has to fail.

## What the cases leave out

The spec leaves these open, or `verso-core` differs from it:

- **Merges where the diff has a choice.** Often a text can be changed into another by several edit scripts of the same length, for example if a paragraph and the blank line after it are inserted next to another blank line. Section 8.1 doesn't say which one to take, and the merge can depend on it. The same goes for the words of a line (Section 8.3.3). In every case in `merge.json` but two, all of the shortest scripts lead to the same result. The two are `sub-line/moved-word-same-deletion` and `sub-line/repeated-word-same-insertion`: they have `dependsOnDiff`, and the result for the scripts that `verso-core` takes. So passing all cases doesn't show that two implementations merge every document the same way ([#131](https://github.com/verso-md/verso/issues/131)).
- **Commit messages that aren't in NFC or contain a CR** (Section 4.1.1, [#132](https://github.com/verso-md/verso/issues/132)), and comments and replacements that aren't in NFC (Sections 4.2 and 4.3). All texts in the ID cases are already in NFC.
- **Email addresses with letters outside ASCII** (Section 5.1.1). The spec defines how to lowercase them only for agent names ([#133](https://github.com/verso-md/verso/issues/133)).
- **Characters that depend on the Unicode version** (Sections 3.7 and 5.1.1).

## Changing them

The expected values follow from the spec, not from what an implementation does, except for the two cases named above that depend on the diff. If a case fails, find out which of the two is wrong before you change it. Changes under `spec/` need an independent review.
