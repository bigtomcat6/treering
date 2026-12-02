# Emoji shortcode data

`emoji_table.rs` is generated, not edited by hand. It contains the shortcode
aliases and glyphs from GitHub's [gemoji](https://github.com/github/gemoji)
dataset, tag `v4.1.0` (`db/emoji.json`), used under the MIT license. The full
attribution is in the repository's `THIRD-PARTY-NOTICES.md`.

Regenerate the table from a gemoji checkout with:

```sh
python3 gpui/src/text/emoji/generate.py path/to/gemoji/db/emoji.json \
    > gpui/src/text/emoji/emoji_table.rs
```
