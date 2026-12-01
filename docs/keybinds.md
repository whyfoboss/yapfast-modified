# Keybinds

Keys held together that do something in any app, as Discord's keybinds:
push to talk, push to mute, toggling mute, deafen and the input mode. They
work in Discord and Matrix calls alike.

## In settings

Settings → Keybinds lists them as Discord's page does. "Add a Keybind" adds
one doing nothing (Unassigned) with no keys, as Discord's does; each has an
action, its keys with "Record keybind", a remove button, and Discord's words
for what the action does. The actions offered are Discord's Push to Talk
(Normal), Push to Mute, Toggle Mute, Toggle Deafen and Toggle VAD (push to
talk or voice activity). Push to Talk does something only in push to talk,
as in Discord, and is watched only then.

Settings → Voice & video records the push-to-talk keybind, as Discord's page
does: it's watched beside the page's (see
[Discord's microphone](discord/voice.md#push-to-talk) for what push to talk
sends).

Recording takes the keys pressed together, up to four, and ends once they're
all up again; Escape, pressed first, stops without changing anything. On
Windows, Mouse 4 (Back) and Mouse 5 (Forward) record too. While anything
records, keybinds don't fire, so pressing a toggle's keys to record them
doesn't toggle it; ones held already go on until their keys come up. Closing
settings or leaving the Voice / Keybinds section cancels active recording and
unpauses keybinds automatically. `src/ui/keybinds.rs` has the page and the
recorder.

## Kept in layout.json

A key is kept by its scan code, as winit gives it, so it's the same key on any
keyboard layout, with its name and, for the portal below, its keysym. Mouse 4
and 5 have reserved values in the same field. The keys of a keybind are kept as
its last key, with the others before it in `with`:

```json
"push_to_talk_key": { "scancode": 50, "name": "M", "trigger": "m",
                      "with": [{ "scancode": 29, "name": "Left Ctrl", "trigger": "Control_L" }] },
"keybinds": [{ "id": 1, "action": "toggle_deafen", "keys": { "scancode": 32, "name": "D" } }]
```

A single key is kept as before keybinds had more, and a build from then
reads a combination as its last key: `layout.json` that fails to read loses
every setting, so nothing here may fail on an older or newer file. An action
from a later build reads as Unassigned. Each keybind's `id` names its shortcut
for the portal (`keybind-<id>`), so the desktop keeps what it allowed when
others are removed; the Voice page's is `push-to-talk`, as before.

## Matching keys

`src/keybinds.rs` turns key events into keybinds on whichever thread hears
them, looking through the few keys bound; it allocates only when the
keybinds change.

- A keybind fires when its last key goes down with the others held. Other
  keys held as well don't stop it, so push to talk works while moving in a
  game. A key going down again before coming up is a repeat and changes
  nothing, so a toggle happens once a press.
- In a combination, Ctrl, Shift, Alt and Super hold on either side, and
  settings name them without one ("Ctrl + Shift + M"); a modifier alone is
  the side recorded ("Right Ctrl").
- Among the keybinds one key completes, a toggling one gives way to one that
  holds all its keys and more, so Ctrl+Shift+D doesn't also fire Ctrl+D, as
  Discord's do. Holding ones always hold.
- Two push-to-talk keybinds hold until both are up.
- Losing the keys, as when the window loses the focus or the X server goes,
  lets everything go.

Push to talk and push to mute set `yapfast_core::push_to_talk`'s atomics
from that thread, so the microphone never waits on the window. Toggles go to
the window's event loop and run as its mute and deafen buttons do, sounds
included; Toggle VAD changes the Voice page's input mode.

## Hearing keys in other apps

| Desktop | How | Checked |
| --- | --- | --- |
| Wayland | The xdg-desktop-portal GlobalShortcuts portal: one session binds a shortcut for each keybind, described by its action and offering its keys as the preferred trigger in the shortcuts specification's words (`CTRL+SHIFT+m`), and runs it from Activated to Deactivated. The desktop matches the keys, may ask to allow each shortcut or give it others, and the page says what it gave each. KDE Plasma, Hyprland and GNOME from 48 have the portal | Against a stand-in portal on a private bus (`the_portal_binds_the_keybinds_and_runs_them`); not on a real desktop |
| X11 | XInput 2's raw key events on the root window, which come whatever window has the focus and leave the keys to it | Under Xvfb, with xdotool typing (`x11_hears_the_keys_whatever_has_the_focus`) |
| Windows | A low-level keyboard hook (`WH_KEYBOARD_LL`), and a mouse hook (`WH_MOUSE_LL`) when Mouse 4 or 5 is bound, on a thread of their own, which see releases, unlike `RegisterHotKey`, and pass every event on | Keyboard under Wine 10.0 with `SendInput` (`the_hook_hears_the_keys_go_down_and_up`); scan codes and the mouse in unit tests; not on real Windows |

On Windows, the main window handles its own winit events in the foreground.
The low-level hooks post background input to their message loop, where it is
matched outside the hook callback. Both paths share one set of held keys,
so repeats do not toggle twice, even when a key stays down as focus changes.
Leaving window focus releases temporary microphone actions. On return,
Windows key state reconciles any missed release. Reopening from the tray
updates the watcher's target window without changing its saved keybinds.

The hook uses the same scan codes as winit. Keyboard software that supplies
only a virtual key is mapped using the foreground keyboard layout. Windows'
synthetic Left Ctrl for AltGr holds nothing. A matched shortcut can take
priority over a built-in shortcut, a focused button, and Mouse 4/5 navigation.
An unbound character still follows the ordinary typing path.

While a global push-to-talk or push-to-mute binding is held, a 250 ms timer
checks for a key-up Windows did not deliver, for example during a switch to
the secure desktop. The timer stops when the binding is released.

Where none of these works, as on a wlroots desktop such as Sway, which has no
GlobalShortcuts, the window's own key events stand in, so keybinds work while
Yapfast is in front, and settings say so, as Discord's browser client does.
The watcher runs while any keybind is set, in calls or not, and with the
window closed to the tray: a thread blocked on the X server or in the hooks'
message loop, or the portal's task on the network runtime. Changing a keybind
starts it again, which on Wayland is a new portal session.

Each binding also carries an `enabled` flag (`true` by default, omitted in
`layout.json` when `true` so existing files deserialize without changes). Turning
a binding off in Settings → Keybinds keeps it stored in `layout.json` while
excluding it from `watched_keybinds()`, so disabled keybinds neither register
OS-level portals/hooks nor match inside the window.

## Built-in application shortcuts

`src/shortcuts.rs` implements layout-independent in-window shortcuts using exact
modifier sets (`zoom::Modifiers`, tracking Ctrl/Alt/Shift/Super) and winit
`PhysicalKey::Code(...)`. Window-event dispatch in `src/ui.rs` enforces the
priority `Custom Global Keybind > Focused Text Input > Built-in App Shortcut`.
Composer picker shortcuts (`Ctrl+G` for GIFs, `Ctrl+E` for Emoji in
`ui/composer.slint`) also accept Cyrillic key labels (`п`/`П`, `у`/`У`).

| Shortcut | Action |
| --- | --- |
| `Ctrl+/` | Toggle the keyboard shortcuts cheat sheet (`ShortcutsDialog`) |
| `Ctrl+,` | Toggle User Settings |
| `Ctrl+K` / `Ctrl+F` | Open Quick Switcher / focus channel search (works on non-Latin layouts) |
| `Ctrl+I` | Toggle Inbox |
| `Ctrl+Shift+M` / `Ctrl+Shift+D` | Toggle mute / deafen while in voice |
| `Ctrl+Shift+U` | Toggle the member list |
| `Alt+Up` / `Alt+Down` | Step to the previous / next channel |
| `Ctrl+Alt+Up` / `Ctrl+Alt+Down` | Step to the previous / next server |
| `Alt+Left` / `Alt+Right` | Navigate conversation history back / forward |
| `Esc` / `Shift+Esc` | Mark the open channel read (when no input/overlay/browsing focus holds Escape) / mark the current server read |
| `E`, `R`, `T`, `P`, `F`, `C`, `Del` / `Backspace` | Edit, Reply, Create Thread, Pin, Forward, Copy, or Delete while keyboard-browsing timeline messages |
