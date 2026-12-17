# Writing docs

This guide covers every doc in `docs/`, whoever the reader is, and the comments in the code.
[Placing docs](placing.md) says where a doc goes, and [maintaining docs](maintaining.md) says what
keeps it true. Two page types have guides of their own: [architecture pages](architecture-pages.md)
and [capability pages](capability-pages.md).

## Write for one reader doing one thing

Before writing, name the reader and what they're trying to do. Each page answers one of four needs,
following [Diátaxis](https://diataxis.fr/):

| The reader wants to... | Page type   | It reads like                                  |
| ---------------------- | ----------- | ---------------------------------------------- |
| learn by doing         | tutorial    | a lesson with a guaranteed result              |
| get a task done        | how-to      | steps, starting from where they already are    |
| look something up      | reference   | exact, complete and terse, the way a table is  |
| understand why         | explanation | prose about design, constraints and trade-offs |

The guides in `docs/guides/`, this one included, are rules for working here and sit outside the
four. So do records, which keep what happened: a benchmark campaign, an investigation, an audit.

Don't mix types on one page. A reference page that stops to justify a design loses the reader who
came to look something up. Put the why in the explanation page and link to it.

## Show before you tell

Open every page with what the reader needs first, in two or three sentences. Next comes whatever
shows the thing fastest: a diagram, a snippet, or for a reference page a table. Only then does the
detail start.

- **Diagrams:** draw one for any structure, flow or ownership split that takes more than a paragraph
  to describe. Use Mermaid in a fenced `mermaid` block, which GitHub renders. Keep a diagram to
  about a dozen nodes, and split it by zoom level when it grows past that.
- **Snippets:** show real usage for any command, interface, file format or config. Copy it from
  something that runs, label the fence with its language, and cut it down to the part that matters.
  A feature that isn't built has no snippet yet; don't invent one.

## Keep it light

Dense docs get skimmed, and skimming misses the line that mattered. These limits are targets, so
break one when the content needs it, not by habit.

- A paragraph or list item makes one point in at most 5 sentences.
- A table cell holds a phrase. Anything that needs a full sentence goes below the table.
- A page past 400 lines is probably two page types, or two responsibilities, so split it.
- Prose names a path only where the reader has to open that file.
- Give every term one name and keep using it. Define a term the reader might not know when it first
  appears.

Use headings for navigation, not for every thought. Most ideas fit in a paragraph.

The gate's `docs-length` check holds the first and third targets on every page outside
`docs/records/`. A block or a page goes over on purpose by saying why, in a comment the rendered
page doesn't show. A paragraph or list item takes `<!-- long-block: <reason> -->` after its text, on
its last line, since a comment that starts a line ends the paragraph. A page takes
`<!-- long-page: <reason> -->` on a line of its own. A marker on a block or page within its target
fails the check too, so a reason doesn't outlive what it excused.

## Say it plainly

Start with the finding or the action. Use contractions, and pick concrete words over emphatic ones.
Say "is" instead of "serves as". Keep the qualifiers that carry meaning, such as "only on a cache
hit" or "per unit", and cut the ones that are only hedging. Use few em dashes.

Leave these out:

- previews of what a section will say, and recaps at the end
- "it's not X, it's Y" contrasts, and rhetorical questions answered on the spot
- words doing emphasis work rather than carrying meaning, such as robust, seamless, comprehensive,
  crucial, leverage, utilize and delve, and filler such as "it's worth noting"
- claims credited to "experts" or "best practice" without a named source
- emoji, decorative arrows and smart quotes
- the history of how a design got here, unless the live design looks wrong without it

A doc states what's true of the product now. The one exception is a capability's status, which can
name a target not built yet, in the vocabulary
[the capability-pages guide](capability-pages.md#status) defines.

## Code comments

A comment says what the code can't. It gives the constraint, the failure or the fact from outside
that a reader can't get from the code: what an upstream tool prints, why a bound is what it is,
which case a branch guards. It never says what a name, a type or the body already says, and it
never argues that the code is correct. That argument goes in a test or the commit.

### Put each sentence where it belongs

Each sentence goes at the narrowest place that owns it.

- A file's header says what the file owns. After that it holds only what's true across the whole
  file, which no single function, type, branch or value owns.
- The reason for one step, case or value goes at that step, case or value.
- A list of cases, kinds, fields or formats is a reference. It goes where they're defined, or on a
  page in [the reference](../reference/README.md) that the comment links.
- Flow across components, cost growth, lifetimes and failure behaviour go in
  [the architecture](../architecture/README.md), linked from the code, never restated there.
- Measured figures leave comments for [the records](../records/) or the benchmark pages, where a
  new measurement updates them.

Length follows from placement. A header whose every sentence passes stays whole, however long. One
that fails is wrong, however short. A change that adds to a header sorts the whole header again,
and whatever fails moves to its home in the same change.

### Write short sentences

Write short, plain sentences, one idea each. Don't chain clauses with colons and semicolons; split
them. When a comment names more than two things, give each its own sentence or list item. Prefer
plain words to stacked nouns: "the files a run reads", not "a run's source-read set".

Don't document an item whose name and type already say it, such as "the unit's name" on a field
called `name`. Document one when its name and type leave out something a caller needs: units,
ownership, an invariant, when it's empty or absent, or what it costs.

### An example

`nix/declarations-no-builds.sh` opened with a 63-line header. Most of it described each step the
script runs, the order they run in, the space they share and a rule about pipes:

```bash
# `fixtures`: what an implementation decides is the serialized declarations, so each fixture
# repository goes through the producer once and has to come out as
# REFERENCES/<fixture>/declarations.json byte for byte, with the location of the store copy it was
# evaluated from written as `@root@`. ...
#
# the steps run side by side, but for those in `alone`, which run one after another beside the
# rest. ...
#
# under pipefail no reader that stops early, such as `grep -q` or `head`, reads from a pipe: ...
```

Sorted by these rules, the header keeps what the file owns and how it's called:

```bash
# the `registry-no-builds-*` checks' body, run once per Nix implementation with that
# implementation's `nix-instantiate` first on PATH, beside `shikumi` and `git`.
#
# usage: declarations-no-builds.sh LAYER NIXPKGS FIXTURES PLANTED REFERENCES REPOSITORY NIXPKGS_HASH
#        UNWRAPPED OUT [STEP...]
```

Each step's paragraph moved to its `step_` function, and the sentence about `alone` moved to the
array. The rule about pipes went, because [the Nix style guide](nix-style.md#shell-in-nix) states it
and the gate's `lint-pipes` check holds it.

### Rules for every comment

- No sentence in a comment starts with a capital letter unless the word needs one: a name, an
  acronym, an identifier or a marker such as `TODO:`. That covers `//`, `///`, `//!`, `/* */` and
  `#` alike, and every sentence, not only the first. Pages and headings keep normal capitalization.
- A comment line, like a Markdown line, is at most 100 columns wide, the width rustfmt and nixfmt
  lay code out to. Neither formatter wraps a comment, so the gate's `width` check holds it. A line
  that can't break is exempt: a table row, a line of a fenced code block, or one whose overlong
  word, such as a link, wouldn't fit on a line of its own.
- No divider comments: a comment that's only a run of `-`, `=`, `*` or `#`.
- A comment is true of the whole file it sits in, not just its hunk. Touching a file brings every
  comment in it into line with this section, including comments you didn't write.
- A module's `//!` comment says in plain words what it owns, never just its name.
- An `unsafe` block carries a `// SAFETY:` comment that says why each requirement of the call holds.
- A history comment says in two lines or fewer what broke, as an event, and names something
  checkable: a revision, an issue, a test or an upstream version and file. It belongs only where the
  live code reads wrong without it.
- A claim about another system's internals names the upstream version and file it was read at.
- A TODO names the concrete condition it waits on.
- No attribution, model or tool names, task ids or plan stage labels in source or commit messages.

The gate's `comments` check holds the capital letters and the dividers. Placement, restatement and
density stay with review.

Fixed legal and third-party notices are exempt and stay exactly as written.

## Before you finish

- The page opens with what the reader needs, then a diagram, snippet or table.
- It answers one page type, and links out for the others.
- No paragraph runs long, which `docs-length` holds, and no table cell is a sentence.
- Every snippet came from something that runs.
- Every link resolves, which the gate's `links` check holds.
- Nothing names a private consumer or the maintainer's machines, which the `private-names` check
  holds for exact names and your review holds for descriptions.
- Every comment in a file you touched still holds against the whole file.
