# Prose

If you change any of these, a script checks your writing, and CI fails if it finds a problem:

- This book
- The README
- The doc comment on a public item in `core`, `engine`, `cros-kpart` or the CLI
- A flag description in `crates/cli/src/args.rs`
- A `caveats` or `description` value in the config

The rules are in
[`style/STYLE.md`](https://github.com/gregordinary/boot2deb/blob/main/style/STYLE.md). What's
specific to boot2deb is in
[`style/PROFILE.md`](https://github.com/gregordinary/boot2deb/blob/main/style/PROFILE.md),
such as who reads each page and which terms are fixed. The [glossary](../reference/glossary.md)
defines the terms that boot2deb made up.

## Run the checks

```sh
python3 style/prose-lint.py --config prose-lint.toml
python3 style/prose-lint.py --config prose-lint.toml --voice
```

You need Python 3.11 or newer and nothing else. The first command checks what a script can
count, such as sentence length and the fixed terms. The second looks for problems with the
voice of the text. See [The voice checks](#the-voice-checks).

To work on one file, add its path and one of these:

| Option | What it prints |
| --- | --- |
| `--all` | Every finding from the first command, with the lines around it |
| `--voice --detail all` | Every finding from the voice checks |
| `--soft` | Things that never fail a build and need your judgment, such as an em dash |

`--census` covers every file at once, and counts the findings for each rule.

## The tone

The README is the page to copy. It talks to the reader as "you", uses everyday words, and keeps
the technical terms. Write a new page of this book the same way.

`voice.conversational` in `prose-lint.toml` lists the pages that are written like that. If you
rewrite a page in this tone, add it to the list. The `register` family then checks it for:

- A page that never says "you"
- A paragraph with "you" in more than two sentences
- A step that starts with "You" instead of the verb
- "Where" used to mean "if"
- "Alone" used to mean "only"

## The voice checks

Each voice check is called a *family*, and looks for one kind of problem. Examples are a
heading that's a whole sentence, or a word that has a more common equivalent.
`prose-lint.toml` runs each family in one of three modes:

| Mode | When CI fails | Families |
| --- | --- | --- |
| `hard` | On any finding | `internal`, `agent`, `first_paragraph` |
| `ratchet` | If a page has more findings than before | `house_word`, `residue`, `history`, `self_assessment`, `bold_hazard`, `characters`, `erratum`, `glossary` |
| `report` | Never | All the others, including `register` |

Before you edit a page, print its findings and use them as a list of things to look at:

```sh
python3 style/prose-lint.py --config prose-lint.toml --voice --detail all docs/src/press.md
```

`style/REVIEWING.md` explains how to work through them. A script can be wrong about a sentence.
If the sentence is right, leave it alone and report the check.

## Existing findings

Some pages had findings when a check was added. Two files record how many, and those numbers
can only go down:

- `voice-pending.txt` has a count for each page and `ratchet` family. If you fix some, lower
  the count, and delete the line when it gets to zero.
- `prose-pending.txt` does the same for the first command. It's empty, so every page has to
  pass in full.

To write either file again from the current text, use `--baseline` or `--voice --baseline`. Only
do that if the counts have gone down, or after you update the script.

## Fixing a failure

Read the sentence before you change it. A failing sentence is often out of date as well, with
a wrong number or a link to a section that's been renamed. Fix what it says first.

If a sentence is too long, split it. Don't squeeze the same words under the limit.

If the text has to quote a word that the check rejects, put the word in backticks. For a longer
passage, turn the check off around it and give the reason. The marker has to start its line:

    <!-- prose-lint: off -- the reason this block is exempt -->
    ...
    <!-- prose-lint: on -->

Two errors are about the setup and not about your page. The script stops if it can't read
`style/PROFILE.md`. It also stops if that file refers to a Rust item that doesn't exist any
more, which usually means the item was renamed.

## Generated pages

Two pages are generated, so the script checks the text they're made from:

- `reference/support-matrix.md` comes from `boot2deb support-matrix --markdown`, which uses the
  `caveats` in the config.
- `reference/cli-flags.md` comes from `boot2deb cli-reference --markdown`, which uses the doc
  comments in `crates/cli/src/args.rs`.

Edit the source, then generate the page again. `args.rs` is also the only file whose private
doc comments are checked, because they all appear in `--help` and on that page.
