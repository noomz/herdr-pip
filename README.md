# herdr-pip

A [herdr](https://github.com/herdrdev/herdr) plugin that shows another
pane's live output in a small window over your current view, like
picture-in-picture. Pick a pane, keep working, and glance at it while an agent
runs.

- On herdr with floats, the peek is a **non-modal float**. You keep typing in
  your panes underneath, and herdr hides the float while its source pane is
  focused.
- On stock herdr 0.9.5 (no floats), the peek is a **modal popup**. It takes all
  input until you close it.

Terms used below (peek, source pane, picker, mirror) are defined in
[GLOSSARY.md](GLOSSARY.md).

## Install

Requires herdr 0.9.5 or later on macOS or Linux, and a Rust toolchain.

```sh
git clone https://github.com/noomz/herdr-pip
cd herdr-pip
cargo build --release
herdr plugin link .
```

`herdr plugin link` does not run a build step, so build before you link, and
run `cargo build --release` again after each update.

Check that herdr sees it:

```sh
herdr plugin list   # - herdr-pip (PiP) enabled
```

## Keybinding

Add this to `~/.config/herdr/config.toml`:

```toml
[[keys.command]]
key = "prefix+shift+p"
type = "plugin_action"
command = "herdr-pip.peek"
description = "PiP: peek at a pane"
```

`prefix+shift+p` is free in herdr's defaults. If you already use it, try
`prefix+o`. Reload with `herdr server reload-config` or restart herdr.

You can also open a peek without a key:

```sh
herdr plugin action invoke herdr-pip.peek
```

## Use

The peek opens on the **picker**: every pane except the focused one, panes that
need attention first (`!` blocked, `*` done, then working, idle and plain
shells).

| Picker key | Action |
|---|---|
| type | filter by name or agent status |
| `↑`/`↓`, wheel, or `j`/`k` (empty filter) | move |
| Enter or click a row | peek at that pane |
| Esc | clear the filter, then close |
| `q` (empty filter) or click `[x]` | close |

After you choose a pane, the peek shows its **mirror**. The top row shows the
source and status, and a clickable `[x]`.

| Mirror key | Action |
|---|---|
| Enter or click the mirror | jump: focus the source pane |
| `p` or Tab | back to the picker |
| `+` / `-` | make the peek larger / smaller |
| `=` | reset the size |
| `m` | switch between image and text mirror |
| Esc, `q`, or click `[x]` | close |

The mirror is read-only: other keys do nothing, and nothing is sent to the
source pane.

- In a float, a jump keeps the peek. herdr hides it while the source is focused
  and shows it again when you leave. In a popup, a jump closes the peek.
- If the source pane closes, the peek goes back to the picker with
  `source closed`.

### Panes on other machines

If herdr has saved SSH machines (`herdr machine list`), the picker also lists
their panes. Local panes appear at once. Each machine's panes are added when
they arrive, in attention order with the Local panes. A machine's rows start
with its label, for example `! [gpu] work/api/claude · blocked`, so typing
`gpu` shows only that machine's panes.

The last picker line shows the state of each machine:

- `gpu …`: its panes are loading.
- `gpu 4`: 4 of its panes are listed.
- `gpu: <reason>`: herdr could not reach it. herdr waits about 20 seconds
  before it gives up. You can use the picker while it waits.

The mirror of a machine's pane streams over `ssh` in batch mode, so the
machine must accept your key without a password or passphrase prompt. A key
loaded in `ssh-agent` works. herdr-pip runs the machine's `herdr` at the path that
herdr saved when it first connected to the machine, else the `herdr` on the
machine's `PATH`. The top row shows `connecting` until the first frame
arrives. If the connection drops, the peek goes back to the picker with
`gpu: connection lost: <reason>`.

Limits:

- herdr cannot switch your view to another machine. A jump focuses the pane on
  that machine, and the peek stays open with
  `focused on gpu · select gpu to see it`. When you select `gpu` in the
  sidebar, that pane has focus.
- herdr can focus a pane on another machine only if an agent runs in it. For
  any other pane, the top row shows `gpu: jump needs an agent pane`.
- A peek opened on Local is not drawn while another machine is selected in the
  sidebar.
- A peek opened while you view another machine runs on that machine's herdr,
  if herdr-pip is installed there. Its picker lists that machine's panes and
  the machines saved there.
- The peek checks the source's size every 2 seconds for a Local pane and every
  10 seconds for a machine's pane, because each check is an ssh call.

### Size

The peek has the source pane's shape at a scale of 50% (20–100%, steps of 10),
clamped to 90%×85% of the tab. `+`, `-` and `=` change the scale. It is saved
in `$XDG_STATE_HOME/herdr-pip/scale` (default `~/.local/state/herdr-pip/scale`)
and applies to every later peek.

A float resizes at once. A popup cannot resize: it keeps the size it opened
with (60%×50% when it opens on the picker), the keys save the scale for the
next peek, and the top row shows `resize needs floats`. The picker is always
60%×50%.

## Image mirror and text mirror

herdr-pip draws the mirror in one of two ways.

- **Image mirror**: the whole source screen as a scaled-down picture, up to 5
  times per second and only when it changes. It needs a terminal with the kitty
  graphics protocol (for example kitty or Ghostty), and herdr passing kitty
  images through (the default). herdr-pip checks this when the peek starts.
- **Text mirror**: real text, the source's last rows and left columns, as many
  as fit, up to 10 times per second. It is used when the terminal has no kitty
  graphics.

Press `m` in the mirror to switch. The choice is saved in
`$XDG_STATE_HOME/herdr-pip/mode` and applies to every later peek. Without kitty
graphics, `m` shows `image mirror needs kitty graphics`.

An open peek costs CPU in herdr and in your terminal, not only in herdr-pip:
herdr streams the source to the peek, and decodes and re-sends every picture.
With a busy source, the text mirror is the cheaper choice. Measured on a
157×105 source printing 20 lines per second (total CPU of herdr, the terminal
and herdr-pip): no peek 9%, text mirror 42%, image mirror 85%. With an idle
source, both cost close to nothing.

The image mirror uses fixed dark colours, because the peek cannot read your
herdr theme. With a light theme, the picture is still dark.

### Font

The image mirror draws text with a bundled copy of JetBrains Mono Regular
(licence: [assets/JetBrainsMono-OFL.txt](assets/JetBrainsMono-OFL.txt)).
Characters that the font does not have are drawn as boxes. To use another
monospace font, set `PIP_FONT` in the herdr server's environment:

```sh
PIP_FONT=/path/to/Font.ttf
```

If the font cannot be loaded, the peek uses the bundled font and shows the
error in the top row.

## Environment

| Variable | Effect |
|---|---|
| `PIP_FONT` | Font file (TTF/OTF) for the image mirror. |
| `PIP_SOURCE` | Pane id: `w1:p3` on this server, or `w1:p3@gpu` on the saved machine `gpu` (its label or id). `herdr-pip launch` with this set skips the picker. |
| `XDG_STATE_HOME` | Where the scale and mode files are saved. |

To open a peek on a known pane from a script inside herdr:

```sh
HERDR_PLUGIN_ID=herdr-pip PIP_SOURCE=w1:p3 \
  ~/path/to/herdr-pip/target/release/herdr-pip launch
```

For a pane on a saved machine, `launch` reads the machine's panes over ssh
before the peek opens:

```sh
HERDR_PLUGIN_ID=herdr-pip PIP_SOURCE=w1:p3@gpu \
  ~/path/to/herdr-pip/target/release/herdr-pip launch
```

## Licence

MIT. The bundled font is under the SIL Open Font License 1.1.
