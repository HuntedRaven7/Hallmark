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
| Review PR in session | `alt+6` | `⌥6` | `Alt+6` | `pr_review.open` |
| Next PR review section | `alt+7` | `⌥7` | `Alt+7` | `pr_review.next_section` |
| Approve pull request | `alt+8` | `⌥8` | `Alt+8` | `pr_review.approve` |
| Request changes on pull request | `alt+9` | `⌥9` | `Alt+9` | `pr_review.request_changes` |
| Confirm PR review mutation | `mod+alt+shift+6` | `⌥⇧⌘6` | `Ctrl+Alt+Shift+6` | `pr_review.confirm` |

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
| Open agent task tab | `mod+alt+w` | `⌥⌘W` | `Ctrl+Alt+W` | `agent.open_task_tab` |
| Create isolated agent worktree | `mod+alt+shift+a` | `⌥⇧⌘A` | `Ctrl+Alt+Shift+A` | `agent.create_worktree` |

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
| Next repository group | `mod+alt+shift+right` | `⌥⇧⌘→` | `Ctrl+Alt+Shift+→` | `tabs.group_next` |
| Previous repository group | `mod+alt+shift+left` | `⌥⇧⌘←` | `Ctrl+Alt+Shift+←` | `tabs.group_previous` |
| Cycle target branch for active group | `mod+alt+shift+0` | `⌥⇧⌘0` | `Ctrl+Alt+Shift+0` | `tabs.group_target` |
| Switch to repository group 1 | `mod+shift+6` | `⇧⌘6` | `Ctrl+Shift+6` | `tabs.group_switch_1` |
| Switch to repository group 2 | `mod+shift+7` | `⇧⌘7` | `Ctrl+Shift+7` | `tabs.group_switch_2` |
| Switch to repository group 3 | `mod+shift+8` | `⇧⌘8` | `Ctrl+Shift+8` | `tabs.group_switch_3` |
| Switch to repository group 4 | `mod+shift+9` | `⇧⌘9` | `Ctrl+Shift+9` | `tabs.group_switch_4` |

## Lane

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Focus lane board | `mod+alt+l` | `⌥⌘L` | `Ctrl+Alt+L` | `lane.focus_board` |
| Next lane | `alt+right` | `⌥→` | `Alt+→` | `lane.next` |
| Previous lane | `alt+left` | `⌥←` | `Alt+←` | `lane.previous` |
| Create lane in active session | `mod+shift+n` | `⇧⌘N` | `Ctrl+Shift+N` | `lane.new` |
| Move lane left | `mod+alt+left` | `⌥⌘←` | `Ctrl+Alt+←` | `lane.move_left` |
| Move lane right | `mod+alt+right` | `⌥⌘→` | `Ctrl+Alt+→` | `lane.move_right` |
| Apply lane to workspace | `mod+alt+a` | `⌥⌘A` | `Ctrl+Alt+A` | `lane.apply` |
| Unapply lane from workspace | `mod+alt+e` | `⌥⌘E` | `Ctrl+Alt+E` | `lane.unapply` |
| Start commit in focused lane | `mod+alt+c` | `⌥⌘C` | `Ctrl+Alt+C` | `lane.start_commit` |
| Push focused lane | `mod+alt+g` | `⌥⌘G` | `Ctrl+Alt+G` | `lane.push` |
| Create PR for focused lane | `mod+alt+shift+p` | `⌥⇧⌘P` | `Ctrl+Alt+Shift+P` | `lane.create_pr` |
| View PR for focused lane | `mod+alt+shift+r` | `⌥⇧⌘R` | `Ctrl+Alt+Shift+R` | `lane.view_pr` |
| Toggle commit rail order | `mod+alt+shift+o` | `⌥⇧⌘O` | `Ctrl+Alt+Shift+O` | `lane.toggle_order` |
| Toggle changed files on selected commit | `mod+alt+shift+f` | `⌥⇧⌘F` | `Ctrl+Alt+Shift+F` | `lane.toggle_files` |
| Next commit card in lane | `mod+alt+down` | `⌥⌘↓` | `Ctrl+Alt+↓` | `lane.next_card` |
| Previous commit card in lane | `mod+alt+up` | `⌥⌘↑` | `Ctrl+Alt+↑` | `lane.previous_card` |

## Stack

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Create dependent child branch | `mod+alt+h` | `⌥⌘H` | `Ctrl+Alt+H` | `stack.create_child` |
| Restack active stack | `mod+shift+u` | `⇧⌘U` | `Ctrl+Shift+U` | `stack.restack_stack` |
| Move branch up in stack | `mod+shift+up` | `⇧⌘↑` | `Ctrl+Shift+↑` | `stack.move_up` |
| Move branch down in stack | `mod+shift+down` | `⇧⌘↓` | `Ctrl+Shift+↓` | `stack.move_down` |
| Move branch to next stack | `mod+shift+right` | `⇧⌘→` | `Ctrl+Shift+→` | `stack.move_to_stack` |
| Confirm pending stack operation | `mod+shift+enter` | `⇧⌘↩` | `Ctrl+Shift+Enter` | `stack.confirm` |
| Cancel pending stack operation | `mod+shift+escape` | `⇧⌘⎋` | `Ctrl+Shift+Esc` | `stack.cancel` |

## Commit

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Commit staged lane changes | `mod+alt+shift+t` | `⌥⇧⌘T` | `Ctrl+Alt+Shift+T` | `commit.submit` |
| Cancel commit editor | `mod+alt+shift+escape` | `⌥⇧⌘⎋` | `Ctrl+Alt+Shift+Esc` | `commit.cancel` |

## Commit card

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Edit message of selected commit | `mod+alt+shift+e` | `⌥⇧⌘E` | `Ctrl+Alt+Shift+E` | `commit.edit_message` |
| Uncommit selected file from commit | `mod+alt+shift+d` | `⌥⇧⌘D` | `Ctrl+Alt+Shift+D` | `commit.uncommit_file` |
| Undo commit (leave changes uncommitted) | `mod+alt+shift+z` | `⌥⇧⌘Z` | `Ctrl+Alt+Shift+Z` | `commit.undo_commit` |
| Squash selected commit with previous | `mod+alt+shift+g` | `⌥⇧⌘G` | `Ctrl+Alt+Shift+G` | `commit.squash_previous` |
| Split selected commit (empty commit + changes) | `mod+alt+shift+m` | `⌥⇧⌘M` | `Ctrl+Alt+Shift+M` | `commit.split` |
| Move selected commit card up | `mod+alt+shift+k` | `⌥⇧⌘K` | `Ctrl+Alt+Shift+K` | `commit.card_up` |
| Move selected commit card down | `mod+alt+shift+j` | `⌥⇧⌘J` | `Ctrl+Alt+Shift+J` | `commit.card_down` |
| Move selected commit to next lane | `mod+alt+shift+l` | `⌥⇧⌘L` | `Ctrl+Alt+Shift+L` | `commit.move_to_lane` |
| One-click undo of last history rewrite | `mod+alt+shift+q` | `⌥⇧⌘Q` | `Ctrl+Alt+Shift+Q` | `commit.undo_rewrite` |

## Assignment

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Focus Unassigned column | `mod+shift+1` | `⇧⌘1` | `Ctrl+Shift+1` | `assignment.focus_unassigned` |
| Focus Lanes column | `mod+shift+2` | `⇧⌘2` | `Ctrl+Shift+2` | `assignment.focus_lanes` |
| Focus diff pane | `mod+shift+3` | `⇧⌘3` | `Ctrl+Shift+3` | `assignment.focus_diff` |
| Next unassigned change | `mod+alt+j` | `⌥⌘J` | `Ctrl+Alt+J` | `assignment.next` |
| Previous unassigned change | `mod+alt+k` | `⌥⌘K` | `Ctrl+Alt+K` | `assignment.previous` |
| Assign selection to focused lane | `mod+alt+enter` | `⌥⌘↩` | `Ctrl+Alt+Enter` | `assignment.to_lane` |
| Assign selection to new lane | `mod+alt+shift+n` | `⌥⇧⌘N` | `Ctrl+Alt+Shift+N` | `assignment.to_new_lane` |
| Commit to new branch / Start session | `mod+alt+shift+b` | `⌥⇧⌘B` | `Ctrl+Alt+Shift+B` | `unassigned.commit_to_new_session` |
| Opt in to streaming huge diff | `mod+alt+shift+i` | `⌥⇧⌘I` | `Ctrl+Alt+Shift+I` | `unassigned.load_huge_diff` |
| Unassign selection from lane | `mod+alt+shift+u` | `⌥⇧⌘U` | `Ctrl+Alt+Shift+U` | `assignment.unassign` |

## Absorb

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Absorb selection into commit | `alt+shift+e` | `⌥⇧E` | `Alt+Shift+E` | `absorb.into_commit` |
| Next absorb target commit | `mod+alt+shift+down` | `⌥⇧⌘↓` | `Ctrl+Alt+Shift+↓` | `absorb.next_target` |
| Previous absorb target commit | `mod+alt+shift+up` | `⌥⇧⌘↑` | `Ctrl+Alt+Shift+↑` | `absorb.previous_target` |
| Confirm absorb preview | `mod+alt+shift+enter` | `⌥⇧⌘↩` | `Ctrl+Alt+Shift+Enter` | `absorb.confirm` |
| Cancel absorb preview | `mod+alt+shift+x` | `⌥⇧⌘X` | `Ctrl+Alt+Shift+X` | `absorb.cancel` |

## Edit mode

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Enter edit mode for selected commit | `alt+shift+q` | `⌥⇧Q` | `Alt+Shift+Q` | `edit_mode.enter` |
| Save and exit edit mode | `mod+alt+shift+s` | `⌥⇧⌘S` | `Ctrl+Alt+Shift+S` | `edit_mode.save` |
| Cancel edit mode | `alt+shift+u` | `⌥⇧U` | `Alt+Shift+U` | `edit_mode.cancel` |

## Timeline

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Next operation in timeline | `mod+alt+i` | `⌥⌘I` | `Ctrl+Alt+I` | `timeline.next` |
| Previous operation in timeline | `mod+alt+m` | `⌥⌘M` | `Ctrl+Alt+M` | `timeline.previous` |
| Preview selected operation snapshot | `mod+alt+q` | `⌥⌘Q` | `Ctrl+Alt+Q` | `timeline.preview` |
| Undo selected operation | `mod+alt+z` | `⌥⌘Z` | `Ctrl+Alt+Z` | `timeline.undo` |
| Cycle timeline session filter | `mod+alt+d` | `⌥⌘D` | `Ctrl+Alt+D` | `timeline.filter_next` |

## Split

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Split view horizontally | `mod+alt+shift+h` | `⌥⇧⌘H` | `Ctrl+Alt+Shift+H` | `split.horizontal` |
| Split view vertically | `mod+alt+shift+v` | `⌥⇧⌘V` | `Ctrl+Alt+Shift+V` | `split.vertical` |
| Close split pane | `mod+alt+shift+c` | `⌥⇧⌘C` | `Ctrl+Alt+Shift+C` | `split.close` |
| Swap split panes | `mod+alt+shift+w` | `⌥⇧⌘W` | `Ctrl+Alt+Shift+W` | `split.swap` |
| Focus next split pane | `alt+shift+g` | `⌥⇧G` | `Alt+Shift+G` | `split.focus_next` |
| Focus previous split pane | `alt+shift+v` | `⌥⇧V` | `Alt+Shift+V` | `split.focus_previous` |
| Toggle synchronized hunk navigation | `mod+alt+shift+y` | `⌥⇧⌘Y` | `Ctrl+Alt+Shift+Y` | `split.sync_navigation` |
| Shrink first split pane | `mod+alt+shift+pageup` | `⌥⇧⌘⇞` | `Ctrl+Alt+Shift+Page Up` | `split.sash_decrease` |
| Grow first split pane | `mod+alt+shift+pagedown` | `⌥⇧⌘⇟` | `Ctrl+Alt+Shift+Page Down` | `split.sash_increase` |

## Focus

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Open focus pane | `mod+5` | `⌘5` | `Ctrl+5` | `focus.open` |
| Show staged diff in focus | `alt+3` | `⌥3` | `Alt+3` | `focus.source_staged` |
| Show unstaged diff in focus | `alt+4` | `⌥4` | `Alt+4` | `focus.source_unstaged` |
| Show outgoing diff in focus | `alt+5` | `⌥5` | `Alt+5` | `focus.source_outgoing` |
| Select next commit in lane | `alt+pagedown` | `⌥⇟` | `Alt+Page Down` | `focus.next_commit` |
| Select previous commit in lane | `alt+pageup` | `⌥⇞` | `Alt+Page Up` | `focus.previous_commit` |

## Desktop

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Open repository… | `mod+o` | `⌘O` | `Ctrl+O` | `desktop.open_repository` |
| Follow system theme | `mod+alt+y` | `⌥⌘Y` | `Ctrl+Alt+Y` | `desktop.follow_system` |
| Use Yaru Mixed theme | `alt+shift+h` | `⌥⇧H` | `Alt+Shift+H` | `desktop.mixed_theme` |

## Theme

| Command | Settings chord | macOS | Linux / Windows | Command ID |
| --- | --- | --- | --- | --- |
| Cycle theme mode | `mod+shift+t` | `⇧⌘T` | `Ctrl+Shift+T` | `theme.cycle_mode` |
| Select next accent | `alt+shift+a` | `⌥⇧A` | `Alt+Shift+A` | `theme.select_accent` |
| Reset theme to default | `alt+shift+r` | `⌥⇧R` | `Alt+Shift+R` | `theme.reset` |
