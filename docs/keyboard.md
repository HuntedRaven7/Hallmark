# Keyboard shortcuts

<!-- Generated from `default_commands()` in `../crates/hallmark-app/src/shell.rs` by
     `../crates/hallmark-app/tests/keyboard_reference.rs`. Do not edit by hand.
     Run `HALLMARK_UPDATE_KEYBOARD_DOCS=1 cargo test -p hallmark-app --test keyboard_reference`
     to regenerate after changing commands. -->

Hallmark's command registry (`../crates/hallmark-app/src/command.rs`) gives every action a stable
command id, title, category and default chord. Press `mod+p` to open the command palette and
search by title, category or id; `mod+k` opens the in-app keybindings view.

## Platform modifier notes

- Chords are stored in Rune's canonical form (`mod+p`, `alt+shift+l`, ...). `mod` is
  `ChordMod::Primary`: **⌘ (Command) on macOS** and **Ctrl on Linux and Windows**. `alt` is
  Option (⌥) on macOS and Alt on Linux/Windows.
- The **Settings chord** column is the canonical string accepted by `Chord::parse` and
  `Keymap`; **macOS** and **Linux / Windows** columns show `Chord::label_on` for each
  platform. On macOS, `⌘` and `⌃` (Ctrl) are different physical keys; `mod` uses `⌘`.
- Bindings can be changed with `CommandRegistry::rebind` or a user `Keymap`; conflicts in
  default chords are rejected on all three platforms. Persisting user keymaps in the desktop
  settings UI is planned for M1.
- Non-command text editing keys (arrow keys, Home/End, Backspace, ...) are handled by the
  focused text field; see the [user guide](user-guide.md) for view-specific workflows.

## Default commands

Commands are grouped by category in registration order.

## Shell

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Open command palette | `mod+p` | `⌘P` | `Ctrl+P` | `palette.open` |
| Focus next control | `tab` | `⇥` | `Tab` | `shell.focus_next` |
| Focus previous control | `shift+tab` | `⇧⇥` | `Shift+Tab` | `shell.focus_previous` |
| Toggle sidebar | `mod+b` | `⌘B` | `Ctrl+B` | `shell.toggle_sidebar` |

## Palette

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Close command palette | `escape` | `⎋` | `Esc` | `palette.close` |
| Next palette result | `down` | `↓` | `↓` | `palette.next` |
| Previous palette result | `up` | `↑` | `↑` | `palette.previous` |
| Run selected command | `enter` | `↩` | `Enter` | `palette.execute` |

## View

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Go to Changes | `mod+1` | `⌘1` | `Ctrl+1` | `view.changes` |
| Go to Review | `mod+2` | `⌘2` | `Ctrl+2` | `view.review` |
| Go to History | `mod+3` | `⌘3` | `Ctrl+3` | `view.history` |
| Go to Worktrees | `mod+4` | `⌘4` | `Ctrl+4` | `view.worktrees` |
| Show keybindings | `mod+k` | `⌘K` | `Ctrl+K` | `view.keymap` |

## Workspace

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Open agent sessions | `mod+alt+v` | `⌥⌘V` | `Ctrl+Alt+V` | `workspace.agent_sessions` |
| Open operations timeline | `mod+alt+t` | `⌥⌘T` | `Ctrl+Alt+T` | `workspace.operations` |
| Open settings | `mod+alt+s` | `⌥⌘S` | `Ctrl+Alt+S` | `workspace.settings` |
| Select target branch | `mod+alt+b` | `⌥⌘B` | `Ctrl+Alt+B` | `workspace.target_branch` |
| Fetch upstream commits | `mod+alt+f` | `⌥⌘F` | `Ctrl+Alt+F` | `workspace.fetch` |
| Update from upstream | `mod+alt+u` | `⌥⌘U` | `Ctrl+Alt+U` | `workspace.update` |
| Switch repository | `mod+alt+r` | `⌥⌘R` | `Ctrl+Alt+R` | `workspace.repo_switcher` |

## Diff

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Next hunk | `mod+down` | `⌘↓` | `Ctrl+↓` | `diff.next_hunk` |
| Previous hunk | `mod+up` | `⌘↑` | `Ctrl+↑` | `diff.previous_hunk` |
| Toggle side-by-side diff | `mod+d` | `⌘D` | `Ctrl+D` | `diff.mode_toggle` |
| Toggle whitespace display | `mod+shift+w` | `⇧⌘W` | `Ctrl+Shift+W` | `diff.toggle_whitespace` |
| Toggle CRLF markers | `mod+shift+m` | `⇧⌘M` | `Ctrl+Shift+M` | `diff.toggle_crlf` |
| Toggle syntax highlighting | `mod+shift+s` | `⇧⌘S` | `Ctrl+Shift+S` | `diff.toggle_syntax` |
| Toggle word highlights | `mod+shift+e` | `⇧⌘E` | `Ctrl+Shift+E` | `diff.toggle_words` |

## History

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Focus history message search | `mod+f` | `⌘F` | `Ctrl+F` | `history.focus_search` |
| Focus history author filter | `alt+a` | `⌥A` | `Alt+A` | `history.focus_author` |
| Focus history path filter | `alt+p` | `⌥P` | `Alt+P` | `history.focus_path` |
| Clear history filters | `mod+shift+f` | `⇧⌘F` | `Ctrl+Shift+F` | `history.clear_filters` |
| Next commit in history | `alt+down` | `⌥↓` | `Alt+↓` | `history.next_commit` |
| Previous commit in history | `alt+up` | `⌥↑` | `Alt+↑` | `history.previous_commit` |
| Open selected commit diff | `alt+enter` | `⌥↩` | `Alt+Enter` | `history.open_commit` |
| Toggle drag mode (Reorder / Squash) | `alt+shift+m` | `⌥⇧M` | `Alt+Shift+M` | `reorder.mode` |
| Preview moving commit up | `alt+shift+up` | `⌥⇧↑` | `Alt+Shift+↑` | `reorder.move_up` |
| Preview moving commit down | `alt+shift+down` | `⌥⇧↓` | `Alt+Shift+↓` | `reorder.move_down` |
| Preview squash with previous commit | `alt+shift+s` | `⌥⇧S` | `Alt+Shift+S` | `reorder.squash` |
| Confirm rewriting published history | `alt+shift+c` | `⌥⇧C` | `Alt+Shift+C` | `reorder.confirm_published` |
| Apply previewed history operation | `alt+shift+enter` | `⌥⇧↩` | `Alt+Shift+Enter` | `reorder.apply` |
| Cancel preview or abort operation | `alt+shift+x` | `⌥⇧X` | `Alt+Shift+X` | `reorder.abort` |
| Undo last history rewrite | `alt+shift+z` | `⌥⇧Z` | `Alt+Shift+Z` | `reorder.undo` |
| Toggle commit for multi-commit cherry-pick | `alt+shift+t` | `⌥⇧T` | `Alt+Shift+T` | `cherry.toggle_selection` |
| Next cherry-pick target branch | `alt+shift+b` | `⌥⇧B` | `Alt+Shift+B` | `cherry.cycle_target` |
| Preview cherry-pick onto target branch | `alt+shift+p` | `⌥⇧P` | `Alt+Shift+P` | `cherry.preview` |

## Changes

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Select staged changes | `alt+1` | `⌥1` | `Alt+1` | `changes.staged_section` |
| Select unstaged changes | `alt+2` | `⌥2` | `Alt+2` | `changes.unstaged_section` |
| Next changed file | `alt+j` | `⌥J` | `Alt+J` | `changes.next_file` |
| Previous changed file | `alt+k` | `⌥K` | `Alt+K` | `changes.previous_file` |
| Stage file | `alt+s` | `⌥S` | `Alt+S` | `changes.stage_file` |
| Unstage file | `alt+u` | `⌥U` | `Alt+U` | `changes.unstage_file` |
| Stage all changes | `mod+shift+a` | `⇧⌘A` | `Ctrl+Shift+A` | `changes.stage_all` |
| Discard file changes | `alt+d` | `⌥D` | `Alt+D` | `changes.discard_file` |
| Confirm discard | `alt+y` | `⌥Y` | `Alt+Y` | `changes.confirm_discard` |
| Cancel discard | `alt+n` | `⌥N` | `Alt+N` | `changes.cancel_discard` |
| Undo last discard | `alt+z` | `⌥Z` | `Alt+Z` | `changes.undo_discard` |
| Stage selected hunk | `alt+h` | `⌥H` | `Alt+H` | `changes.stage_hunk` |
| Unstage selected hunk | `alt+r` | `⌥R` | `Alt+R` | `changes.unstage_hunk` |
| Stage selected line | `alt+l` | `⌥L` | `Alt+L` | `changes.stage_line` |
| Unstage selected line | `alt+shift+l` | `⌥⇧L` | `Alt+Shift+L` | `changes.unstage_line` |
| Load full large file diff | `alt+o` | `⌥O` | `Alt+O` | `changes.load_large_file` |

## Review

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Toggle pre-push review drawer | `mod+r` | `⌘R` | `Ctrl+R` | `review.toggle_drawer` |
| Mark current hunk reviewed | `mod+shift+r` | `⇧⌘R` | `Ctrl+Shift+R` | `review.mark_reviewed` |
| Mark all outgoing hunks reviewed | `alt+m` | `⌥M` | `Alt+M` | `review.mark_all_reviewed` |
| Jump to next risk flag | `alt+f` | `⌥F` | `Alt+F` | `review.next_risk` |
| Suppress first risk flag with reason | `alt+x` | `⌥X` | `Alt+X` | `review.suppress_flag` |
| Run configured verification | `mod+shift+v` | `⇧⌘V` | `Ctrl+Shift+V` | `review.run_verify` |
| Push reviewed commits | `mod+shift+p` | `⇧⌘P` | `Ctrl+Shift+P` | `review.push` |

## Worktrees

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Refresh worktree dashboard | `alt+shift+f` | `⌥⇧F` | `Alt+Shift+F` | `worktree.refresh` |
| Next worktree | `alt+shift+j` | `⌥⇧J` | `Alt+Shift+J` | `worktree.next` |
| Previous worktree | `alt+shift+k` | `⌥⇧K` | `Alt+Shift+K` | `worktree.previous` |
| Open / switch to selected worktree | `alt+shift+o` | `⌥⇧O` | `Alt+Shift+O` | `worktree.switch` |
| Create worktree from dashboard inputs | `alt+shift+w` | `⌥⇧W` | `Alt+Shift+W` | `worktree.create` |
| Remove selected worktree | `alt+shift+d` | `⌥⇧D` | `Alt+Shift+D` | `worktree.remove` |
| Confirm force removal of dirty worktree | `alt+shift+y` | `⌥⇧Y` | `Alt+Shift+Y` | `worktree.confirm_remove` |
| Cancel pending worktree removal | `alt+shift+n` | `⌥⇧N` | `Alt+Shift+N` | `worktree.cancel_remove` |

## Agent Review

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Toggle agent review panel | `alt+v` | `⌥V` | `Alt+V` | `agent.toggle_panel` |
| Toggle grouping by intent | `alt+g` | `⌥G` | `Alt+G` | `agent.group_by_intent` |
| Dismiss selected agent finding | `alt+e` | `⌥E` | `Alt+E` | `agent.dismiss_finding` |
| Confirm applying suggested change | `alt+c` | `⌥C` | `Alt+C` | `agent.confirm_suggestion` |
| Re-run verification for agent findings | `alt+t` | `⌥T` | `Alt+T` | `agent.run_verify` |
| Approve selected permission request | `alt+q` | `⌥Q` | `Alt+Q` | `agent.approve` |

## Session

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| New session tab | `mod+t` | `⌘T` | `Ctrl+T` | `tabs.new` |
| Create branch lane session | `mod+alt+n` | `⌥⌘N` | `Ctrl+Alt+N` | `tabs.new_branch_lane` |
| Close active session tab | `mod+w` | `⌘W` | `Ctrl+W` | `tabs.close` |
| Pin / unpin active tab | `mod+alt+p` | `⌥⌘P` | `Ctrl+Alt+P` | `tabs.toggle_pin` |
| Next session tab | `mod+tab` | `⌘⇥` | `Ctrl+Tab` | `tabs.next` |
| Previous session tab | `mod+shift+tab` | `⇧⌘⇥` | `Ctrl+Shift+Tab` | `tabs.previous` |
| Move active tab left | `alt+shift+left` | `⌥⇧←` | `Alt+Shift+←` | `tabs.move_left` |
| Move active tab right | `alt+shift+right` | `⌥⇧→` | `Alt+Shift+→` | `tabs.move_right` |
| Show all session tabs | `mod+alt+o` | `⌥⌘O` | `Ctrl+Alt+O` | `tabs.overflow` |
| Close tab menu | `mod+alt+x` | `⌥⌘X` | `Ctrl+Alt+X` | `tabs.close_menu` |
| Switch to tab 1 | `mod+alt+1` | `⌥⌘1` | `Ctrl+Alt+1` | `tabs.switch_1` |
| Switch to tab 2 | `mod+alt+2` | `⌥⌘2` | `Ctrl+Alt+2` | `tabs.switch_2` |
| Switch to tab 3 | `mod+alt+3` | `⌥⌘3` | `Ctrl+Alt+3` | `tabs.switch_3` |
| Switch to tab 4 | `mod+alt+4` | `⌥⌘4` | `Ctrl+Alt+4` | `tabs.switch_4` |
| Switch to tab 5 | `mod+alt+5` | `⌥⌘5` | `Ctrl+Alt+5` | `tabs.switch_5` |
| Switch to tab 6 | `mod+alt+6` | `⌥⌘6` | `Ctrl+Alt+6` | `tabs.switch_6` |
| Switch to tab 7 | `mod+alt+7` | `⌥⌘7` | `Ctrl+Alt+7` | `tabs.switch_7` |
| Switch to tab 8 | `mod+alt+8` | `⌥⌘8` | `Ctrl+Alt+8` | `tabs.switch_8` |
| Switch to tab 9 | `mod+alt+9` | `⌥⌘9` | `Ctrl+Alt+9` | `tabs.switch_9` |

## Focus

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Open focus pane | `mod+5` | `⌘5` | `Ctrl+5` | `focus.open` |
| Focus next workspace column | `alt+right` | `⌥→` | `Alt+→` | `focus.column_next` |
| Focus previous workspace column | `alt+left` | `⌥←` | `Alt+←` | `focus.column_previous` |
| Show staged diff in focus | `alt+3` | `⌥3` | `Alt+3` | `focus.source_staged` |
| Show unstaged diff in focus | `alt+4` | `⌥4` | `Alt+4` | `focus.source_unstaged` |
| Show outgoing diff in focus | `alt+5` | `⌥5` | `Alt+5` | `focus.source_outgoing` |
| Select next commit in lane | `alt+pagedown` | `⌥⇟` | `Alt+Page Down` | `focus.next_commit` |
| Select previous commit in lane | `alt+pageup` | `⌥⇞` | `Alt+Page Up` | `focus.previous_commit` |

## Theme

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Cycle theme mode | `mod+shift+t` | `⇧⌘T` | `Ctrl+Shift+T` | `theme.cycle_mode` |
| Select next accent | `alt+shift+a` | `⌥⇧A` | `Alt+Shift+A` | `theme.select_accent` |
| Reset theme to default | `alt+shift+r` | `⌥⇧R` | `Alt+Shift+R` | `theme.reset` |
