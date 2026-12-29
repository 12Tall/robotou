<p align="center">
  <img src="../assets/icon/robotou.png" width="128" alt="robotou carrot engineer logo">
</p>

# Usage and configuration

The carrot engineer also appears on the empty welcome screen and on interactive
`robotou --version` output. The terminal title is `🥕 robotou — <workspace>` while the app runs;
local preview and edit pages use the same icon as their favicon.

## Common shortcuts

Press Alt+K to open or revisit the shortcut list in the current tab.
The first section shows hints from the pane you came from, including learned
actions that have disappeared from the bottom row. Pressing Alt+K again while
the list has focus keeps your filter and scroll position.
Use Ctrl+F to filter by key, action or command, then Esc to clear the filter.
Scroll with the arrow keys, Page Up, Page Down or the mouse wheel.
The default preset uses Alt+A and Alt+N so
terminals that cannot distinguish Ctrl+Shift from Ctrl can use them directly.
Your own keymap takes precedence. Text fields and shells keep their editing keys.

In the Linux [SSH interface picker](#automatic-ssh-routing-on-linux), use ↑/↓ to move and Space or Enter to
toggle an interface. Ctrl+S applies the selection to future connections. Esc discards the changes.

### Mac keyboards and SSH

In the macOS desktop window, use **left Option (⌥)** for Alt shortcuts and **right Option**
to type accents and symbols. Use **Fn+↑ / Fn+↓** to page. **⌘+Shift+[ / ]** invokes the
current Option+Page Up / Page Down bindings unless the bracket chord is already mapped.
Unbinding either paging shortcut also removes its alias. Robotou leaves ⌘+Space and ⌘+Tab
to macOS. These shortcuts apply to the focused window only.

For terminal and SSH use, or to avoid holding Option, choose **mac** in **Settings → Keys**
and restart, or set `preset = "mac"`
under `[keys]` in `config.toml`. This works when the workspace runs on Linux
or Windows. Press **F12** (Fn+F12 on a media key row), release it, then
press the second key. Esc cancels. Command and Option keep their usual
terminal behavior. The original bindings remain available.

| Sequence | Default action |
| --- | --- |
| F12 then n, a, k or s | Search, actions, shortcuts or sync all |
| F12 then ↑ or ↓ | Page Up or Page Down |
| F12 then [ or ] | Previous or next workspace tab |
| F12 then { or } | Previous or next live project |
| F12 then ← or → | Previous or next pane sub-tab |
| F12 then q | Quit or leave a collaborative view |

The prefix sends the corresponding Alt shortcut through the active keymap.
For example, changing Alt+N changes F12 then n too. If your terminal uses
F12, move the prefix to a free key in `keymap.toml` and restart.

```toml
[[bind]]
key = "f12"
command = ""
[[bind]]
key = "f7"
command = "keys.prefix"
```

### Common list and form actions

| Action where available | Key |
| --- | --- |
| New list item or message / open or edit / cancel | n / Enter / Esc |
| Start an email, event or task | Open its window and use the toolbar below the title |
| Search or filter / next or previous match | Ctrl+F / F3 or Shift+F3 |
| Mark / select all / copy / save | Space / Ctrl+A / Ctrl+C / Ctrl+S |
| Save a new task or event and start another with the same date or start time | Shift+Enter or click **Save and add** when space permits |
| Rename / delete | F2 / Delete |
| Refresh the current data panel or sync Calendar or Todo | F5 |
| Sync all selected modules once | Alt+S or click **Sync now** in the status bar |
| Retry only failed modules | Click **Retry failed** in the status bar or run `sync.retry` |
| Complete or reopen tasks in Todo, complete linked tasks in Calendar | Click the checkbox or choose **Done** or **Reopen** |
| Open a notification source or copy its details in Alt+M | Enter / Ctrl+C |
| Like, hide or restore a picture in the background panel | Tab to **Like**, **Dislike** or **Restore last**, then Enter |
| Add a local picture or an image URL in the background panel | u / n, then Enter or Ctrl+S to confirm input |
| Refresh the current background source | F5 |
| Previous / next problem | Shift+F8 / F8 |

When a plugin menu is open, click another visible plugin icon once to switch.
Returning to a plugin restores its open form. Confirmation prompts still need a choice.
Use **Actions** or the context menu for additional commands. Custom mappings stay in effect.

## Desktop window

Interactive launches use the desktop when available. Linux checks the X11 and Wayland display variables.
Set `ROBOTOU_DISPLAY=gui` to require a window or `ROBOTOU_DISPLAY=tui` for a terminal.
The explicit resident and attach paths retain their terminal protocol.
Ctrl with +, − or 0 zooms the grid or restores its size. Ctrl+Shift+V pastes.
On Linux, copying and pasting use the native Wayland clipboard when the compositor supports
data control. Other desktops can use X11 or XWayland. Without a system clipboard, text copied
inside robotou remains available to its other panes.
On macOS use Command for zoom and Command+V for paste.
Active bindings in `keymap.toml` take priority over these desktop defaults, including pane-specific overrides.
You can bind F1 through F24. Horizontal wheel and trackpad movements scroll wide browser pages
and reach terminal programs that request mouse reporting.

While an input method is composing text, the desktop underlines the draft and highlights the selected part.
The desktop positions the candidate window using the cursor reported by the input method.
Some X11 input methods only report the end of the draft. Near the right edge the draft moves left to stay visible.
Cancelling clears the draft. Only confirmed text goes to the active input.

On Linux, Windows and macOS the menus share the title bar with three window controls.
The low leaves minimize the window. The whole carrot maximizes it or restores its previous size.
The crossed-out hole closes it. Drag the title to move the window or double-click it to maximize or restore.
Set `integrated_titlebar = false` under `[desktop]` and restart to use the system title bar.

In a narrow window the plugin row first reduces spacing, then shows icons with unread counts.
Use `…` to open the menu when more plugins are available. Alt+A opens the action list below the launcher row.

The window uses the same seven menus, command bindings and session manager as the terminal.
Alt+I opens Sessions. Alt+4 shows the terminal. Closing the window hides it if the tray is available.
A red dot blinks on the tray icon for unseen notifications, including those from background sessions.
Hover or open the tray menu for the count and latest source, such as Mail, Calendar or Agent.
The tray omits message bodies, account names and file paths. An Agent reply sends one notice when its text is complete.
On Linux, click the blinking icon or choose **Pending notifications** in the tray or Help menu to view all open sessions.
Alerts appear first, newest first within each group. Opening this list stops blinking for the displayed notifications.
It leaves them pending until dismissed or expired. New arrivals can light the icon again.
If a dialog or a settings window is open, finish it first and click again.
Press **F5** or click **Refresh** to reload the list. **Enter** or a click opens the source in its own session.
**Delete** or **Dismiss** moves one item to its original session’s history without switching sessions.
Open **Notifications** with **Alt+M** or run `messages` to review only the current session, including its history.
Launch Robotou again with the same profile or use **Show Robotou** from the tray to return.
Unsaved buffers, terminals and tasks stay in the process when hidden.
**Quit** in the tray lists all open sessions and unsaved files before closing every session and terminal.
When leaving a workspace with unsaved edits, **Cancel** keeps the workspace open.
Choose **Discard and leave** only if you intend to lose those edits. The buttons
keep their positions when the labels change.
Press Esc to cancel. A pending transfer or file operation can block shutdown.
Closing a single session continues with another project if one is open.
A plain launch restores the saved tabs and focuses the previous active session.
Deleted sessions and sessions owned by another process are skipped.
Explicit paths, `--session` and `--fresh` take priority.

**Settings → Appearance and language → Launch Robotou at login** is off by default.
Changing it updates the current user's login entry immediately.
Linux uses XDG autostart, Windows uses the current user's Run key and macOS uses a LaunchAgent.
The setting is stored as `desktop.autostart`. Use the Settings control to register or remove the system entry.

After a successful in-app update, Robotou saves open sessions and restarts.
An update from the CLI also notifies the running owner of the same profile and installation in single-instance mode.
Checking for updates alone never restarts the app. Unsaved files or temporary terminals require confirmation.
Cancel to keep working and use the installed build at the next launch.
An installed macOS application bundle still requires replacing Robotou.app as a whole.
Without a system tray, closing the window runs the regular quit checks. On Linux the desktop needs a StatusNotifierItem host.
Set `tray = false` under `[desktop]` in config.toml to use quit on close next time.
On narrow windows, the file and Agent sidebars shrink together to keep the middle pane usable.
Expanding the window restores the saved sizes.

A shell inside the window can display a subset of the Kitty graphics protocol.
Direct transfers support RGB, RGBA, PNG, zlib and chunks. The limits per terminal are 16 MiB per image,
64 MiB of decoded images, 64 images and 256 placements.
File transfers, shared memory, animation and full Kitty keyboard emulation are outside this subset.
Use a direct transfer for SSH. Programs may require explicit graphics settings.

### Desktop calendar

The GUI opens a [translucent month view](architecture/desktop-wallpaper.png) at the lower right of the desktop.
It stays behind application windows and remains visible when the workspace is in the tray.
Click the gear at the top of the calendar to open its settings.
Hold Ctrl and double-click a date to open its day agenda. A disabled Calendar prompts you to enable it.
Under Settings → Desktop, enable `calendar_plain_double_click` to allow ordinary double-clicks too.
To hide the desktop calendar, turn off `calendar_wallpaper` and restart Robotou.
Use the Calendar controls to add, edit or delete events. Esc backs out one level.
The grid accepts clicks on X11 and Wayland layer-shell desktops. Ctrl detection depends on compositor focus.
Quitting the last project closes the calendar.

The calendar shows ISO week numbers, today’s date and local time.
In Settings, search for `world_clocks` and enter up to two comma-separated time zones,
such as `Europe/London,America/New_York`. Leave it empty for local time only.
Set `weather_city` to show the current temperature and a weather icon. Clear it to turn weather off.
Both fields offer offline suggestions. Type a city, a common Chinese alias or a time zone.
Ctrl+Space lists choices. Use the arrows and Tab to replace the current entry, or Esc to keep typing.
You can also enter a weather city outside the list.
Weather is off by default. The city goes to [Open-Meteo geocoding](https://open-meteo.com/en/docs/geocoding-api).
Robotou uses the first result’s coordinates for [Open-Meteo weather](https://open-meteo.com/en/docs) every 30 minutes.
World clocks and weather update after you save.

On small displays the calendar shrinks to fit the available area. Changes to desktop scaling can take a few seconds to appear.
On X11, the calendar follows the current workspace's reported work area, including panel changes.

The top right shows today's full Chinese lunar date. Under each day, gold festival names and green solar terms
take priority over the lunar date. A new lunar month starts with its month name in Chinese. The heading beside
**Today** lists coinciding observances. English cells use short names where space is limited.
The desktop uses the same offline calendar tables as the month grid, even when the Calendar add-on is disabled.

Enable Calendar to see event markers and today's start times and titles, including Outlook events already synced locally.
The first three entries appear in time order, with all-day events first. A +N count reports additional entries.
The desktop view reads the local calendar without starting a second sync. With Calendar disabled it hides personal events and leaves the lunar calendar visible.

**Screen sharing can reveal titles.** To hide the entire desktop calendar, set `calendar_wallpaper = false` under
`[desktop]` in the user config and restart. This setting is independent of the tray.

```toml
[desktop]
tray = true
calendar_wallpaper = false
```

On X11, transparency requires a compositor. On Wayland, the calendar needs the layer-shell protocol.
If it is unavailable, the workspace still opens. Terminal mode does not create a calendar window.

From an interactive shell, launching the desktop app returns control to the shell.
Use `robotou --wait` to keep it attached. The TUI stays in the foreground.
DB and plugin launchers occupy the second toolbar. Windows under 12 rows high use a single row.

### Screenshots, scrolling capture and OCR

Press **Ctrl+Alt+A** while Robotou has focus, or choose **Edit → Screenshot, scrolling capture and OCR**.
You can also run `screenshot` or rebind `screen.capture` in the keymap. Requires a local graphical desktop.

- Drag over a region or press Ctrl+A for the full screen. Enter copies the image. Ctrl+S saves a PNG.
- Press L for scrolling capture. Scroll down slowly in the original window, keeping part of each view visible.
  Choose Done to review the joined image. If matching fails, scroll back a little. Fixed footers can interfere.
- Press O to extract and edit text locally. Copy text or press Ctrl+Enter to finish. Esc goes back or cancels.
- On Linux install Python 3, Tk, Pillow and Tesseract with language packs for the text you read.
  Debian packages include `python3-tk python3-pil tesseract-ocr tesseract-ocr-eng tesseract-ocr-chi-sim`.
  On Wayland, Tk needs XWayland. Also allow screen capture and install a compatible `grim`, `gnome-screenshot` or KDE Spectacle.
  Set `ROBOTOU_CAPTURE_PYTHON` to an absolute interpreter path to override the default.
  Capture works on the local display even in an SSH workspace. No images are sent to an OCR service.

### Rich preview setup

On the desktop, opening Markdown, HTML, PDF or a supported image previews it in the editor area.
Choose **Edit source** in the Files menu for Markdown or HTML.
For Markdown, choose **Edit Markdown visually** or press **v** in a Markdown preview.
On the desktop, visual editing opens inside the original editor pane. **Esc** exits visual editing.
Close the visual editor before closing its tab. Unsaved edits prompt for confirmation.
Memos keep their own window.
The toolbar is shared with memos. **Ctrl+M** toggles source.
**Ctrl+S** saves through the original editor tab. It checks the file on disk before writing.
For SSH, the first confirmation covers the workspace copy. Check the main window for the host sync result.
Keep that tab selected and unchanged. If it changes, copy your draft and compare it with the current source.
Visual editing accepts up to 1 MiB. Documents that cannot round-trip stay in source mode.

Use **Preview in workspace** from View, a file context menu or the context menu of an open HTML message.
Alt+A also accepts `file preview_rich [path]`. The text preview shares the editor tab strip.

For PNG, JPEG or the first frame of a GIF, the desktop window draws the image directly.
The same action works on SSH files with read access. Reopening the same image in the current workspace tab keeps its zoom.
Use F to fit, 1 for actual pixels, + or − or the wheel to zoom, and drag or press arrows to pan.
F5 reads the image again. Esc closes the image tab.
Switching away releases the decoded image and its worker. Returning reads the file again at the previous zoom and position.
This can require another SSH read. Split panes that remain visible keep their images.

Markdown supports tables, tasks, strikethrough, footnotes, definition lists and GitHub alerts.
Label fenced code with its language for syntax highlighting.
Write inline math as `$x^2$` and display math as `$$\frac{a}{b}$$`.
The desktop WebView renders mathematical notation with MathML.
A fenced `mermaid` block draws a diagram locally. Unsupported diagrams remain readable as code.
Each document can render up to 12 diagrams.
Each diagram is limited to 8 KiB, 160 lines, 160 nodes and 320 edges.
Use `![label](<images/a b.png>)` or encode spaces as `%20` in image paths.

Desktop previews read up to 16 MiB of Markdown, HTML, HTML mail or PDF data.
Each page can contain up to 16 million pixels.
Scroll with the wheel, arrows or PgUp/PgDn. Use the toolbar or Left and Right to switch pages.
Long Markdown and script-disabled HTML documents continue on the next page when you scroll past the bottom.
At the bottom of a PDF page, PgDn advances to the next page. At the top, PgUp goes back.
F5 renders the same snapshot again.
Reopen to read source edits. A mail tab clears its contents when the vault locks.
The first render starts as soon as the content and view size are available.
While you resize a window, the [mail reader](architecture/desktop-mail-body-resize.png)
and rich preview tabs keep the current page visible if its pixels fit within 4 MiB.
The final size is rendered after 150 ms without another size change.
Returning to the original size during that interval reuses the retained page.
When you switch tabs or workspaces, pending renders stop. Hidden pages above 4 MiB release their pixels immediately.
Smaller static pages remain cached for up to 15 seconds. Static documents restore the saved page and scroll position.

Desktop builds use Wry. Document previews and the memo editor no longer need Python or Qt.
The screen capture tool has its own dependencies. SSH servers and static Linux terminal builds need no GUI libraries.

| Platform | HTML, Markdown, mail and memos | PDF |
|---|---|---|
| Linux desktop | GTK 3 and WebKitGTK 4.1 runtime libraries are required at startup | `/usr/bin/pdfinfo` and `/usr/bin/pdftoppm` from Poppler |
| Windows x64 | Microsoft Edge WebView2 Runtime | Bundled Rust renderer |
| macOS | System WKWebView | Bundled Rust renderer |

To build the desktop on Debian or Ubuntu, install `libgtk-3-dev` and `libwebkit2gtk-4.1-dev`.
For a terminal-only build, use `cargo build --locked -p robotou --no-default-features --features mail`.

The renderer uses a private process for each page. Markdown, memo previews and mail keep page scripts disabled.
HTML file previews allow scripts by default. Press **j** to toggle scripts for that document.
Click a button or field to interact with the page inside the editor. Use Tab to move between controls.
Press **Esc** to return to preview shortcuts such as **e** and **j**. Paste up to 4 KiB at a time.
A scripted page keeps a private WebView while visible. Hiding the tab, resizing it, changing script mode or pressing F5
can reload the document and discard temporary form input. Changes in the preview do not edit the file.

### Workspace background

In a desktop window, open **View → Workspace background**. Wide windows also show **Background**.
With a picture enabled, the Agent panel, its message input and the paper behind Markdown,
unstyled HTML and PDF previews are translucent. The Agent panel darkens the picture under
instructions and tool output. Text, selections, photos and explicitly painted page colors
keep their own colors. PDF transparency uses Poppler's `pdftocairo`. On systems with only
`pdftoppm`, PDF pages keep a white background. Private dialogs stay opaque.
Use **Enable** or select a thumbnail. This feature is off by default. All sources share one slideshow.
The source label identifies the current image. **Credits** shows its attribution and terms.

Click **Upload** (**u**) and use Ctrl or Shift to select multiple files. You can also drop several
files onto the window with the panel open. Files are processed one at a time. Invalid files
are skipped and the last successful image becomes the background. Esc stops the remaining imports.
Click **Add URL** (**n**) and paste a direct public HTTPS image link. Redirects are disabled.
Press **Enter** or **Ctrl+S** to add the image, **Ctrl+U** to clear the field or **Esc** to cancel.
The picture becomes the active background and the slideshow pauses. Press **Slideshow** to resume.

You can keep up to 48 personal pictures, including portraits, in `data/workspace-background/`.
PNG, JPEG and WebP are supported up to 16 MiB, 8192 pixels per side and 16,777,216 pixels total.
Robotou saves a local copy without retaining the source URL or path. Clearing the cache keeps these copies.
New file uploads sync automatically to `/Robotou/喜欢的背景` when Quark Drive is enabled and
signed in. The upload queue survives a restart. Files are named by content hash, with their
original bytes and metadata. Pictures added only by URL and earlier private pictures stay local
until you explicitly upload the same file. Likes on personal pictures alone never trigger sync.

Built-in and online catalog pictures must be at least 1.2 times as wide as they are tall.
This filter also applies to new downloads and previously cached previews.
When enabled, Robotou checks the local cache before downloading the current image from GitHub,
[蓝色大肥鱼](https://xn--pssy23gqgbz2d718b.com/) or [极简壁纸](https://bz.zzzmh.cn/). It verifies the image before saving it locally.
If offline, a cached image or its preview is shown. Press **F5** in the panel to retry.

While backgrounds are enabled and visible, Robotou checks the [public index](https://xn--pssy23gqgbz2d718b.com/about)
on first use and every 2–3 days. **F5** also requests a catalog refresh.
It selects static DeepSeek illustrations marked CC0 and adds up to five previews per check.
The gallery holds up to 20 such previews. It also checks the
[厚涂](https://bz.zzzmh.cn/gallery?cat=%E4%BA%8C%E6%AC%A1%E5%85%83&type=%E5%8E%9A%E6%B6%82) and [浓彩](https://bz.zzzmh.cn/gallery?cat=%E4%BA%8C%E6%AC%A1%E5%85%83&type=%E6%B5%93%E5%BD%A9) pages
for up to four new desktop previews per check, retaining up to twelve.
A failed check keeps previously cached images. Full desktop images download on demand.

Click the heart to the left of the minimize button to like the visible picture.
Every click adds another like, including consecutive clicks. Hover to see the total.
A filled heart means you have liked the picture before. The heart occasionally lights up for 12 seconds.
Click the slashed circle left of the heart to hide the visible picture immediately.
The panel, slideshow and manual navigation skip hidden pictures, even offline or after a source refresh.
**Restore last** brings back the most recently hidden picture across all sources, including its likes.
If all pictures are hidden, the workspace stays plain until you restore one or new pictures arrive.
With system window decorations or a keyboard, open the panel and use **Tab** to select **Like**, **Dislike** or **Restore last**.
Press **Enter** or **Space** once per like.

With three or more pictures, each like increases how often the picture appears, with diminishing returns.
When only two pictures remain, they alternate.
Other pictures keep their turns. The slideshow never shows the same picture twice in a row.
Likes and hidden picture IDs stay on this desktop in `config/workspace-hearts.toml`. Previous heart values become starting counts.

When Quark Drive is enabled and signed in, liked public catalog backgrounds are saved to
`/Robotou/喜欢的背景` on the signed-in account. This includes older likes in the gallery and the five retired fixed pictures.
Retired pictures stay out of the slideshow.
Robotou uploads the image once per content hash. It keeps like counts and hidden IDs local.
The background panel shows the save status. **F5** retries failed transfers.
Hiding an image skips pending backups and leaves any cloud copy intact.
The local Quark plugin handles the upload even in SSH workspaces, independently of `.drive`.

Drag the opacity and blur sliders, pause the slideshow, or change the interval from 10 seconds to 30 minutes.
The timer counts focused window time and starts at 30 seconds. **Reset** restores the initial picture
and adjustments. **Hide** disables the background. **Clear cache** asks before deleting cached originals
from all sources and keeps previews, likes and hidden picture IDs. Use **Tab** or **Shift+Tab** to move, **←/→** to adjust,
**Enter** or **Space** to activate and **Esc** to go back. Changes save automatically.

Settings live in `config/workspace-background.toml` and cached originals in `data/cache/workspace-background/`
under `ROBOTOU_HOME`. SSH workspaces use the local desktop's settings and cache.
[Artwork credits and licenses](../assets/workspace/NOTICE.md).

## Navigation

**Sticky scroll** keeps up to three parent rows visible as you scroll a tree.
Click a pinned row to return to it. The branch stays open. Arrow keys keep the current item below the pinned rows.
A one-row pane shows just the current item. The scrollbar still covers the full list.

This works in local and SSH file trees, Git Changes and commit files, both database trees,
memo folders, mail accounts and debug variables. Problems, Replace and Sessions also pin group headings.

| Open `panels` | Scroll to `row_083.rs` | Click the pinned `panels` row |
| --- | --- | --- |
| ![Expanded tree](architecture/sticky-head.png) | ![Three pinned folders](architecture/sticky-scrolled.png) | ![Folder still open](architecture/sticky-clicked.png) |

A new workspace shows the files tree and the editor. Git, the terminal and the agent are
hidden until you open them: click `git`, `term` or `agent` at the right of the top row, or use
Alt+4 for the terminal. Panes are separated by a line; the focused pane's title is highlighted.

| Action | Key / command |
| --- | --- |
| Search everywhere: files, recent places, actions | Alt+N |
| Actions: every command, with its key | Alt+A |
| Go to a symbol of the file | Alt+Shift+N |
| Right-click menu of a pane (cut, copy, paste, go to definition, …; copy and paste in the terminal) | Right click, or Shift+F10 |
| Workspace tabs | Alt+PgUp / Alt+PgDn |
| Pane sub-tabs | Alt+Left / Alt+Right |
| Open file | Alt+N, or `open <path>` |
| Find / replace | Ctrl+F / Ctrl+R |
| Find a text in the project's files, here or on a host; Enter on a line opens it | Ctrl+Shift+F; Alt+3 returns to the open results, or starts a search |
| Preview and replace a text across project files, here or on a host | Alt+Shift+R, Edit → Replace in files, or `project replace [--regex] <text> --with <new text>` |
| Save file | Ctrl+S |
| It changed on disk since you opened it, so it was not saved: save yours over it | `editor overwrite` |
| The same: take the file on disk instead (undo brings yours back) | `editor revert` |
| Toggle terminal | Alt+4 |
| Toggle Files / Session manager / Git / Agent | Alt+1 / Alt+2 / Alt+9 / Alt+0 |
| Problems / Debug | Alt+6 / Alt+5 |
| New terminal / connect to a host / new agent chat | Alt+Shift+T / Alt+Shift+C / Alt+Shift+A |
| Hide every panel (editor only); again brings them back | Ctrl+Shift+F12 (`panels`) |
| Recent files | Alt+N |
| Open a folder, a host, a recent workspace or a session | Alt+O (`workspaces`), or the Sessions menu |
| Switch or manage live workspaces | Alt+I (Sessions), Alt+Shift+PageUp/PageDown to cycle |
| Move the active workspace to another terminal and back (Linux and Windows) | Sessions → Show workspace in a separate window / Return to main window (`session popout`) |
| Open a folder | `workspace open <folder>` (folders are offered as you type) |
| What you changed: this file (unsaved edits, then since the last commit), or everything | Alt+D (`changes`); again on the diff for every file |
| Quote a read-only diff in the Agent draft | **a** uses the selection, or the entire diff if nothing is selected |
| Commit / push (the palette asks or waits for Enter before doing it) | Ctrl+K / Ctrl+Shift+K; both stay in the shell in a terminal. If Shift is not reported, open the palette, type `git push`, then press Enter |
| Zoom the focused pane / show the last messages | Alt+Z / Alt+M |
| Resize the focused pane | Ctrl+Alt+Shift with an arrow, or choose **Resize pane** in Actions for the available directions |
| Save / load a session | `session save [session]` / `session load <session>` |
| New / rename / delete a session | `session new <name>` / `session rename <old> <new>` / `session delete <name>` |
| Remove missing recent folders and their orphaned folder sessions | `workspace prune` |
| Quit and choose whether to keep terminals running | Alt+Q; Ctrl+Q shows documentation in the editor and goes to the pane elsewhere |
| Quit, leaving its terminals running (`robotou` resumes) | `detach` (Ctrl+Alt+D) |
| Show bindings | Alt+K (`keys`) |

`project find <text>` lists the project's lines with that text, up to 1000. Capitals matter only when the text
has one. It reads the files as they are saved, and leaves out what `.gitignore` does, files over 1 MiB
and files that are not UTF-8 text. A new search replaces one still running. In a terminal that cannot
tell Ctrl+Shift+F from Ctrl+F, use the Edit menu or type `project find`.

`project replace <text> --with <new text>` opens a preview without writing, here or on a host.
Space ticks a line or file, Enter opens it, and `a` applies the ticked lines. Open files are edited
in their buffers and stay unsaved; closed files are saved directly only if they still match the
previewed version. On a host, copies with unsent changes or conflicts and databases open in the DB box
are skipped. Quote text with double spaces or spaces at its ends. The last `--with` separates the
search text from the replacement, and nothing after it means delete the matches. A warning says when
closed files already have git changes, when there is no git repository, or when the 1000-line preview
limit leaves more matches unchanged.

The keys above are JetBrains'. For VS Code's, set the preset in `config.toml` (it is read at
start; restart robotou after changing it):

```toml
[keys]
preset = "vscode"   # default: "jetbrains"
```

| Action | VS Code preset |
| --- | --- |
| Search files / all actions / symbols of the file | Ctrl+P / Ctrl+Shift+P / Ctrl+Shift+O |
| Go to definition / usages / rename / quick fix / format | F12 / Shift+F12 / F2 / Ctrl+. / Shift+Alt+F |
| Hover | Ctrl+K (VS Code's Ctrl+K Ctrl+I: robotou keys are single presses) |
| Replace / close file / back, forward | Ctrl+H / Ctrl+W / Ctrl+Alt+Left, Ctrl+Alt+Right |
| Invalid regular expression in the find bar | F1 for the reason, Left/Right to scroll, Esc to return to the same field |
| Terminal / files / git panel / Problems | Ctrl+` / Ctrl+B / Ctrl+Shift+G / Ctrl+Shift+M |
| Next / previous problem | F8 / Shift+F8 |
| New terminal / connect to a host | Alt+Shift+T / Alt+Shift+C |
| Replace in files | Alt+Shift+R (Ctrl+Shift+R is kept for VS Code's refactor key) |
| Commit | Ctrl+K outside the editor and terminal; the editor keeps hover |
| Last messages / all shortcuts | Alt+M / Alt+K |
| Quit | Ctrl+Q, including in the terminal |
| No built-in key outside the git panel because the VS Code key clashes | Push (Ctrl+Shift+K), new agent chat (Shift+Alt+A), zoom (Alt+Z) |

Find (Ctrl+F), go to line (Ctrl+G), the debug keys and the remaining robotou keys are the same in both.
The VS Code preset leaves every Alt+number key unbound. In the terminal, Ctrl+B, Ctrl+P,
Ctrl+W and the git keys stay in the shell. `keymap.toml` applies over either preset.

Menus and hints prefer your active bindings for the focused pane. When you add a
second shortcut, the existing shortcut remains usable until you unbind it.
Use an empty `command` for the same key and scope to remove a binding.

The top row starts with the menus **File, Edit, Sessions, View, Go, Run, Help**: click a word, or press
Alt+F, Alt+E, Alt+I, Alt+V, Alt+G, Alt+U (Run) or Alt+H (in the terminal Alt+F stays the shell's). In a
menu, ↑↓ and Enter, an entry's letter or a click run an entry; ←/→ go to the next menu; Esc
closes it. Each entry shows its key as your preset and `keymap.toml` bind it, and the entries that
do nothing in the focused pane (Comment, Definition, … outside an editor) are dimmed. Below 90
columns the words fold into `≡`, which opens File.

The second toolbar’s default launchers are **⛁ DB, ✉ Mail, ⚷ OTP**, followed by other enabled add-ons.
**⚙ Settings** stays at the far right after the panel toggles. Under **Settings → Add-ons → Launcher order**,
enter IDs separated by spaces, for example `mail calendar todo otp db`. Save to apply immediately.
Omitted launchers follow the specified ones. Reset the field to restore the defaults.
The equivalent setting is `launcher_order = "mail calendar todo otp db"` under `[ui]`.

Mail, OTP, Calendar and Todo show a graphical title icon on Kitty-capable terminals.
A dot indicates unread mail. The bar under the OTP icon counts down the selected timed code. Locking OTP hides the bar.
Other terminals keep the text symbol. Set `ROBOTOU_IMAGE_PROTOCOL=text` to disable graphics.
Narrow Calendar and Todo windows keep the active view name when it fits and use numbered tabs for the rest.
When a whole month cannot fit, Calendar shows a clickable week if at least 21 columns and one row are available.

OTP and Settings
open in a large box over the screen; Esc, a click around the box, `pane close` or the launcher
again closes it, and what it showed is kept for the next time (`launcher toggle <name>` and
`modal close` do the same from the palette). While a settings draft is unsaved the box asks
first. DB and Mail open their boxes the same way (see [SQL](#sql-sqlite) and [Mail](#mail)). When the row is narrow, the launchers keep only
their symbols. Panel labels also shrink when needed.

Plugin actions appear below the window title. Use the arrows or mouse wheel to scroll the toolbar in a narrow window.
Right-click for the context menu.
Alt+A searches actions for the open add-on. Existing shortcuts and command lines remain available.

| Action | Command | Starting point |
| --- | --- | --- |
| New email | `mail new` | The reader's current account. Unlock first if prompted. An empty vault opens account setup. |
| New calendar event | `calendar new` | The selected date and time slot, or 09:00 when no slot is selected. |
| New task | `todo new` | The same task form as **n** in Todo. Today and Tomorrow fill in the due date. |

If the destination already has an open draft or a pending question, finish
or cancel it first. Opening a form never sends a message or commits a new
calendar event or task. Builds without Mail omit **New email**.

**Moving through forms**

| What has focus | Forward | Back | Confirm or dismiss |
| --- | --- | --- | --- |
| Single-line fields in a multi-field form | Tab or ↓ | Shift+Tab or ↑ | Ctrl+S saves where supported |
| Editable suggestions | ↓ | ↑ | Tab or click completes, Esc closes only the list |
| Fixed choices | ↓ or → | ↑ or ← | Enter or Space accepts, Esc cancels |

Use Ctrl+Space in a field with completions to show matches. Choosing a value or
file closes the list. Choosing a folder opens its contents without selecting a file.
Inside multiline text, arrows move the caret. Inside date and time pickers,
arrows change values and Tab moves between parts.

In the Settings overview, click a section on the left or press `[` / `]` to jump
between sections. The sidebar collapses on narrow screens. Press `/` and type a
setting name, dotted key (such as `addons.otp.enabled`), or words from a section or
description. Search uses names and descriptions, not values. Use ↑/↓ or Tab/Shift+Tab
to cycle through matches, Enter to select without editing, or Esc to go back.

robotou starts with one tab, the code tab, and shows no tab strip then. A session that has more
tabs shows them after the launchers, numbered; when they do not fit, the ones other than the
active one shrink to their numbers. Older sessions' web, OTP and settings tabs are left out.

Esc belongs to the focused pane and only cancels: it closes a popup, a search or a selection, and
in the terminal it goes to the program. It never opens anything.

The bottom of the screen holds keyboard hints and the **status bar**, with clickable items:

```
 ⌂ local │  main ⇡1 │ ⊘ 2  ⚠ 5  code › hello.rs                        │ Ln 2, Col 20 │ Rust ✓
```

| Item | Shows | Click |
| --- | --- | --- |
| Place | `⌂ local`, or `⇄` and the host with its connection (`deb@dev: connected · Linux …`); unsent remote files (`1 not on host`) after it | local: recent workspaces; on a host: ports, terminal on the host, close the remote workspace |
| Git | the branch, `⇡` commits ahead of its upstream and `⇣` behind; nothing outside a repository (asked every 5 s, 30 s on a host) | the git panel |
| Problems | `⊘` errors and `⚠` warnings the language servers reported; red when there are errors | Problems |
| Place in the workspace | `tab › pane`, and the pane's own status for panes other than the editor | |
| Notifications | `i` or `!` and the number of pending notices | pending notices; Alt+M shows these and up to 50 recently closed messages |
| Cursor | in an editor, `Ln, Col` and the problem under the cursor | go to a line (the palette on `:`) |
| Language | the file's language and its server: `✓` running, `⟳` starting, `✗` failed | `lsp status` |

The second status row monitors the active workspace host. Click its readings to open **Host monitor**.
F5 refreshes the sample. Tab switches actions, Enter runs the selected action and Esc closes the card.
In an SSH workspace the card and tooltip show the server version, protocol and metrics capability
from the existing connection. An offline connection and a missing sensor are reported separately.
When space allows, **CPU trend** and **Memory trend** show up to 24 samples, oldest on the left.
The range is the minimum and maximum shown. A dot means no reading. A trend needs two valid readings.
The card reuses existing samples in memory. Changing workspace roots or SSH connections clears the history.

- **Disk** shows the share of the workspace filesystem in use. The card shows used, total and available space.
  The read and write rates cover the whole host. Free space reserved by the filesystem may be unavailable to your account.
- **CPU temp** uses Linux CPU sensors where available. A dash marks a missing reading.
  SSH workspaces use the remote server’s measurements. Older servers may omit the new readings.
- In Settings → Status bar, toggle `status_metrics_disk` and `status_metrics_temperature` independently.
  The default interval is two seconds. Narrow windows hide lower-priority readings first.
  Disk use changes color at 90% and 95%. Temperature changes color at 85°C and 95°C.

Alt+M opens notification history over the workspace. Esc returns to the previous editor tab.
The bottom bar shows ♨ for CPU temperature and ▤ for workspace disk use.
Click a dash to check for missing CPU sensors, an inaccessible volume or an older remote daemon.
The server measures the volume containing the workspace and reads CPU sensors available to your login.
On older Linux servers with missing readings, Robotou uses the existing connection to run a read-only
`df` and `/sys` check at most every 15 seconds during ordinary polling. No elevated permissions are requested.
A VM or container may expose no CPU sensors. SSH never substitutes local readings.

Notifications appear above workspace content at the top right. Ordinary notices disappear
after a few seconds. Important alerts such as a failed save stay ahead of successes. Click `×`
on a card to dismiss it. Alt+Shift+M dismisses the selected notice in the list or the first notice outside it.
Click a card to see pending messages. Choose **Clear all notifications and history** to clear both lists.
Unread notices put a red badge on the source panel, tab or plugin when visible.
Choose a pending entry or press **Alt+M** and click a message to open its source.
You can also select a message with ↑/↓ and press **Enter**. If the source is unavailable, the details remain visible.
Use **Copy** or **Ctrl+C** to copy the selected message with its source and time.
Review paths, addresses and other private content before sharing. Opening a notification never retries an operation.
The count opens pending items with a reference number and source. Identical notices from different panes stay separate. Match that number in Alt+M to see the
full text, source, age and whether the notice was closed. Repeated notices from the same source
share one card. Pending important alerts stay available even when the recent history fills up.
When the row is narrow the cursor and the language give way first. While the palette, a menu or
a picker is open its name shows first, on yellow (`PALETTE`, `MENU`, `PICK HOST`).

The row above it is the **input row**: the keys of what is open, each key in bold cyan before what
it does. Click a hint to do what its key does. When the row is too narrow, the focused pane's later
hints are left out; `search` and `all actions` stay. Use Alt+M for the full text of long notices.

Confirmation boxes start on **Cancel**. Use Tab or the arrow keys to select, Enter to choose,
and Esc to go back. Page Up, Page Down and the mouse wheel scroll long explanations without
moving the actions. If a window is too small to review a file operation, enlarge it or press
Esc to cancel. The command palette opens at the top, editor search stays in its pane,
and context menus stay near the pointer. On short screens, moving through a menu scrolls it.

The hints follow what is under the cursor. In the editor: with a selection, copy, cut and
comment; on a problem, quick fix (Alt+Enter, or the key your preset binds) and its message; on a
name in a code file, definition and usages; while the file is unsaved, save; then the usual keys.
In the files tree: on a file, open, download and upload; on a folder, expand and upload here.

The row learns. Each press of a key the row shows counts (in `hints.json` in robotou's data
folder); a hint used five times leaves its place to the next, so the row shows keys you have not
used yet, and `search` and `all actions` leave after three. `[ui] hints` in `config.toml` (or the
settings form) picks `"smart"` (the default, learning), `"always"` (every hint stays) or `"off"`
(no hint row; the panes get its line). Deleting `hints.json` starts the learning over.

| Open | Keys shown |
| --- | --- |
| Nothing (keys go to the focused pane) | The pane's own keys, then search and all actions; with a full-screen program in the terminal (vim, htop, tmux) Esc goes to it, and the line says so |
| The palette | Enter run/open, ↑↓ choose, Insert or Ctrl+Space mark files, Shift+↑/↓ extend file marks, Tab fill in, `?` what to type, Esc clear marks/close |
| The host picker | Enter connect (or choose its folder, from `remote open`); a typed `user@host` is a row too; ↑↓ choose, type to filter |

### The palette

Press **Alt+N** to search files, actions and settings together, or **Alt+A** for actions.
Both accept English and Chinese action titles, command IDs and shortcuts such as
`Alt+S`. Shortcut results follow your keymap and the focused pane. Press **Enter**
to use the shortcut with its configured arguments. Keys handled directly by a pane
may have no named action to list.

Try `日历同步`, `sync.calendar` or `addons.todo.enabled` in **Alt+N**.
Choosing a setting takes you to its control and leaves its value unchanged.
Search uses names and descriptions. An exact setting path or action title takes
priority over fuzzy file matches. A file with the same name keeps precedence.
The first character selects the search scope.

| Typed | Finds |
| --- | --- |
| (nothing) | recent files and commands first, then the project's files, then actions and settings that match |
| `>` | actions: every command, its title and its key; what you ran lately first |
| `@` | symbols of the file in the editor (functions, types, …), from its language server; Enter goes there |
| `:` | a line of the focused file: `:42` or `:42:7` |
| `?` | these prefixes, as rows that fill them in |

Matching is fuzzy (`mrs` finds `src/main.rs`). Delete the `>` to search everything.
**Enter runs** the highlighted
row at once: a file opens, an action runs. An action that needs an argument (`session load
<session>`) is filled in and asks for it in the same box, with its arguments and title shown under
the line and values offered as you type (project files for `open`, tab names for `tab`, folders
for `workspace open`, hosts and their folders for `remote open`); Enter then runs it. ↑↓ (or
PgUp/PgDn, or the wheel) choose a row, Tab puts the highlighted action in the box to add
arguments, Ctrl+U clears, Esc closes. On file rows, Insert or Ctrl+Space marks or unmarks and
moves down, Shift+↑/↓ extends the marks, and Esc clears marks before closing; Space remains text.
Enter opens only marked files in mark order. If the selected file is marked, it opens last and
is active; an unmarked selected row is not added. Marks are paths, so they survive filtering and
hidden marked files remain in the count. A click on a row runs it;
a click outside closes the palette. The last 50 files and actions run from it are remembered
(`palette.json` in the data folder) and come first.

A setting found among everything (`keep running`, `language`, `icons`) opens the settings form at
its row. `@` asks the file's
language server once, when you type it; without a server it says so.

### File and folder pickers

Choose **File → [Open file…](architecture/desktop-picker-files.png)** to browse the workspace,
or **File → [Open local folder…](architecture/desktop-picker-folders.png)** to switch workspaces.
The title shows Local or SSH. The list uses the existing directory listing. Highlighting a file
shows its path and type without reading its contents. In a [narrow window](architecture/desktop-picker-compact.png)
the selected path moves to the bottom edge. Long paths are shortened only for display.

| In a path command | Action |
| --- | --- |
| ↑ ↓ or wheel | Choose a candidate |
| Tab | Fill the highlighted path and stay in the picker |
| Alt+↑ or Parent | Go up a directory, within the available scope |
| With no marks, Enter after moving the highlight or click a name | Enter a directory or use the file |
| With no marks, Enter without moving the highlight | Run the typed path command |
| Ctrl+Enter or Select in Open folder | Open the selected folder as the workspace, or use the typed path if no row is highlighted |
| Esc | Clear any marks first, then close |

#### Open multiple files

In **File → Open file…**, click a checkbox or **Ctrl+click** a file to toggle its mark.
**Insert** or **Ctrl+Space** toggles the current file and moves down.
Use **Shift+↑/↓** or **Shift+click** to extend the range. Directories are skipped.

You can filter, click a directory, use **Tab** to enter it or **Alt+↑** to go up without losing marks.
The [title](architecture/desktop-picker-multi.png) counts all marks and shows how many are outside the current results.
The right pane lists recent marks when space permits. The [narrow view](architecture/desktop-picker-multi-compact.png)
keeps the count above the list.

With marks, clicking another filename toggles it. **Enter** or **Open selected** opens only the marked files,
including hidden ones. A highlighted file becomes active if it was marked.
**Esc** clears all marks and keeps the input. Press it again to close.
**Open local folder…** continues to select one workspace at a time.

Press **F6** or click **Review** to [check every selected path](architecture/desktop-picker-review.png),
including files outside the current directory or filter. Use the arrows, **PgUp/PgDn**, **Home/End**
or the wheel to navigate. The [narrow layout](architecture/desktop-picker-review-compact.png) shows the path on one line.

| In the selection review | Result |
| --- | --- |
| **Delete**, **Insert**, **Ctrl+Space** or click **×** | Remove the mark only. The file on disk is unchanged. |
| **Ctrl+Z** or **Undo** | Restore the last removed mark in its original position. Available until you leave the review. |
| **a** or **Agent draft** | Add the entire selection to the active Agent draft. If any file is unavailable, the review highlights it and the draft stays unchanged. |
| **Enter** or **Open selected** | Open the remaining files with the highlighted file active. An empty list stays open. |
| **Esc** or **F6** | Return to the same directory, filter and cursor position with your revised selection. |

### Suggestions in fields

Path suggestions in mail attachments, SQL setup and settings share the pickers' layout.
The form keeps its own confirmation and cancellation keys.

Path fields list files and folders as you type; Ctrl+Space asks for the list explicitly. Folders
come first and end in `/`, `~` and relative paths keep the form you typed, and hidden names appear
only after a dot. While a form's list is open, ↑↓ moves the highlight, Tab takes it, Esc closes only
the list, and a click takes a row; the wheel scrolls it. Enter takes a row only after ↑↓ or a click,
otherwise it keeps the field's normal meaning. Upload and compose-attachment fields also take
several files: Insert or Ctrl+Space toggles a file and moves down, Shift+↑/↓ extends over files,
Enter takes only the marked items, and Esc clears marks before closing the list.
The upload command accepts directories. The attachment picker accepts files only.
In the attachment picker, click a checkbox or Ctrl+click a file to toggle it.
Shift+click extends the range. Entering a directory preserves earlier marks.
Palette path arguments use the same clear-then-close Esc order. Ctrl+Space relists path
rows only in fields that do not allow marks. Taking a folder lists its contents with no row
highlighted, so
a second Tab still moves to the next field. Local-only fields (uploads, downloads,
exports, OTP imports, saved attachments and key files) never show host paths; remote workspace
paths never show files from this machine. Secret fields never show suggestions.

The same list also offers values robotou already knows: providers, models and effort, tabs and
sessions, hosts, plugins and MCP servers, ports and forwards, SQL connections/schema/history,
browser history, settings choices and environment names, and mail accounts and addresses from
loaded mail. In To, Cc and Bcc it completes only the address at the cursor. No request is made only
to discover agent models, and secret, free-text and terminal-input fields never use this list.

This applies to palette arguments, settings and provider forms, the SQL database form, browser
address, host and ports inputs, OTP import, mail account/compose fields and attachment saving. The
palette keeps its own row style.

After `>` you can also type a whole command line, which runs as typed on Enter. Commands are named
`<pane> <action>`, such as `sql filter`, `term run` or `git commit`. A few that belong to no pane
are one word (`open`, `split`, `quit`, `keys`); none of them is also a pane's action, so a bare
word never means two things. The focused pane's actions work without its name: with the SQL pane
focused, `close` is `sql close`, with the terminal focused `run make` is `term run make`. Another
pane's action is always typed in full; typed bare, it is reported as unknown with the full names
that have it (`run` from the editor: did you mean `term run` or `sql run`?). Sub-tabs of the
focused pane are `subtab new`, `subtab close`, `subtab next` and `subtab prev`.

**Untitled editor tabs.** In a local editor press Alt+T (`subtab new`) to start a
blank tab. Ctrl+S opens `editor save-new ` in the command palette. Enter a filename
(not a path) and confirm the destination in the workspace root. This only creates
new files: Esc or a conflict leaves your draft untitled. After saving, Ctrl+S saves
the same file normally. Remote workspaces do not fall back to a local destination.

**Editor file tabs.** Right-click a file tab to close it, all other files, the tabs to
its left or right, or all files in that editor. The clicked tab sets the boundary even
if you are editing another file. For the active tab press **Shift+F10** then **t**, or
run `editor tabs`. Review the list before a group closes. A star marks unsaved files.
**Esc** cancels the whole operation. Closing a file does not delete it from disk.

A pane of the main area can hold other panes as tabs, one shown at a time: its header then lists
them (`untitled │ untitled`), a click shows one, its `×` or a middle click closes it (so do
Alt+W and Ctrl+F4; unsaved text is asked about first), a right click opens its menu, and dragging one onto
another puts it in that place. `stack new` opens an empty editor as a new tab of the focused
pane; `stack next` and `stack prev` go through them, and Alt+←/→ go on to the next or previous
one past the last or first file of the pane shown. The tabs are kept in the session. The
browser opens here (SQL consoles and mail have their boxes). The numbered tabs of the top row, when there
are several, are dragged the same way (their numbers follow their places).

**Tooltips.** Resting the pointer for a moment on a toolbar button, a tab, a launcher or a panel
word of the top row, a divider, a hint or a status item shows what it is and what a click does, with its key.
It goes when the pointer moves or a key is pressed; `[ui] tooltips = false` turns them off.

**Right-click** opens the pane's menu (Shift+F10 from the keyboard). A pane without entries of its
own offers its toolbar's actions. Use F1 for `all actions…`.

**Toolbars.** Some panes have buttons at the right of their title row; a click runs the action
in that pane, and a dimmed one does not apply now:

| Pane | Buttons |
| --- | --- |
| Files | `+` new file, `+/` new folder, `⟳` refresh, `.*` hidden files |
| Git | `⟳` refresh, `✓` commit, `⇡` push |
| Terminal | `+` new, `×` close |
| SQL console | `▶` run, `▶▶` run all, `■` stop; the db panel `+` new connection |
| Web | `←` back, `→` forward, `⟳` reload |
| Debug | `▶` continue, `↷` step over, `↓` step into, `↑` step out, `■` stop |
| Agent | `+` new chat, `■` stop the reply |

Some terminals cannot tell Ctrl+Shift+letter from Ctrl+letter; Alt+N and Alt+A open the palette
there. For push, open the palette, type `git push`, then press Enter.

### Preview updates

Run `robotou update --preview --check` to see the compatible preview and your current version.
Run `robotou update --preview` to install a newer preview. From 0.10.1 the CLI also asks the running single-instance owner to restart.
Linux previews support these commands from `0.10.0-linux.2`.
Windows x64 and Mac command-line previews support them from `0.10.0-preview.1`.
On macOS, replace the entire Finder app when upgrading to keep the bundle signature intact.
On `linux.1`, download the matching archive and `SHA256SUMS` together and first run
`robotou update --from <archive>`. Use either `--from` or `--preview` in one command.

The preview check matches the platform, including glibc or musl on Linux, and selects the
highest prerelease version from up to 200 recent GitHub releases. It skips drafts and stable
builds. If there is no matching preview it stops. Downloads use the same SHA-256 and startup
checks as stable updates. `--preview --force` also permits reinstalling or downgrading, or
replacing a local build. `--check` never installs, even with `--force`.

The flag applies to one command. It leaves startup checks, the Help menu and SSH server
installation unchanged. To return to stable from a preview, run `robotou update --force`.

### Shell completion

Run `robotou completions install` to install completion for the shell named by `$SHELL` (PowerShell
on Windows), or give it explicitly, such as `robotou completions install bash`. Open a new shell
as the command says. `robotou completions bash|zsh|fish|powershell` prints the script instead.

Tab completes robotou's commands and options, recent local workspaces, local paths, saved
sessions, SSH hosts, server terminal names (`attach`, `kill`, `interrupt`), job IDs for `logs`,
programs for `--shell`, and archive files for `update --from`. Host names come from bounded reads
of literal `Host` entries (including `Include`), unhashed `known_hosts` names, and
`[[remote.hosts]]` profiles; completion never connects to a host or treats discovery as trust.
They are listed in groups such as commands, options, hosts, folders, files, terminals, jobs,
programs and shells. zsh shows each group under its heading, PowerShell names the group in the
tooltip, and bash and fish keep the group order. A completion installed by an older robotou keeps
working; install again to get the current contexts and groups. Dynamic completion has a short
bounded deadline, so a slow or unusual filesystem can yield fewer suggestions; executable and OS
startup latency is outside that deadline.

For terminal line integration (the base for history suggestions), robotou supports Bash 5.1 or
later in the default Emacs editing mode. Older Bash, Vi mode, and setups whose key bindings robotou
cannot verify are left untouched, with integration off. robotou adds its own steps next to your
`PROMPT_COMMAND` hooks and fixed, invisible markers to your prompt. Your hooks still see each
command's real exit status, and robotou never changes your shell options. If `errexit` (`set -e`) is
on when the shell starts, integration stays off. If you turn it on later, robotou restores your
original `PS0`, `PS1` and `PROMPT_COMMAND` at the next prompt and switches itself off. A prompt
framework that rewrites `PS1` and drops robotou's marker also turns integration off.

#### Terminal command history

In integrated Bash 5.1+ panes, robotou records only single-line commands that Bash confirms it
actually added to history after an ordinary typed Enter. Pasted and programmatic commands are not
recorded. Leading-space commands, commands rejected by `HISTCONTROL`/`HISTIGNORE`, lines over 4 KiB,
multiline/control-bearing lines, privilege wrappers (`sudo`, `su`, `doas`, `pkexec`, `run0`), likely
credential or secret options/assignments, and `[terminal] history_exclude` globs are filtered by one
conservative Rust shell lexer. robotou never reads `~/.bash_history` and does not change Bash's
history settings.

The newest 200 entries, up to 256 KiB, are deduplicated per workspace root and shell family. On
Linux and macOS they persist in a private 0700 directory/0600 file under robotou's data directory at
`terminal-history/<workspace-sha256>.json`; terminal history is not included in saved session JSON.
Windows terminal integration is fail-closed and does not record this history yet, and neither do
terminals on remote hosts.
At a supported, focused Bash prompt, typing a non-empty prefix of a recorded command shows the
newest exact history match as a dim grey suffix. The suffix is only an overlay: it is not written to
the terminal or added to Bash's edit line until you accept it. It appears only after Bash's visible
line and cursor agree with the report, and it stops before existing output instead of covering it.
Press unmodified **Right** or **End** to insert the whole suffix that was actually displayed (even if
the pane clipped its visible end) without running the command; Tab always remains Bash's native
completion key. Suggestions are hidden while the cursor is in the middle of the line, in scrollback,
during a selection, after unrelated output, or whenever the prompt report is stale or unsafe.

At the same eligible local Bash prompt, **Ctrl+Space** opens an explicit completion popup. It offers
commands from the `PATH` with which robotou launched Bash and filtered robotou history, paths
relative to Bash's reported directory, local Git branches in the supported `git` contexts, and literal aliases from `~/.ssh/config` for the
first `ssh`, `scp`, or `sftp` argument. Providers run in the background with bounded results and a
short deadline. Up/Down selects, Enter inserts without running the line, Esc closes, and a mouse
click accepts an item. Tab and Shift+Tab always close the popup and go to Bash exactly once. Any
other key closes it and then behaves normally. At an eligible prompt Ctrl+Space is therefore owned
by robotou and no longer reaches Readline's `set-mark`; when eligibility fails it is forwarded as
NUL exactly as before. Relative and empty inherited `PATH` entries are resolved against the reported
directory; if the user changes `PATH` inside Bash, command results can therefore differ from Bash's
current executable set. Completion deliberately refuses words containing quotes, expansions, glob
or brace syntax, `~`, history expansion, or any spelling beyond plain safe characters and
backslash-escaped characters. The popup is available in direct and kept local panes on Linux and macOS,
not remote panes or Windows.

Set `[terminal] suggestions = false` or run `term.suggestions` to hide suggestions and the popup, and stop probing
and recording immediately without deleting the file. Run `term.history_clear` for the current
workspace or `term.history_clear all` for every workspace. The feature is unavailable in
unintegrated panes and unsupported shells/keymaps.

Design details: [terminal shell integration](architecture/terminal-shell-integration.md).

### Workspaces

A workspace is a local folder or a folder on a host, as in a desktop editor. Open one from the
File menu at the left of the top row, the welcome page (shown when no file is open; its `Start`
lines are clickable), or press **Alt+O** to open **Sessions → Manage sessions…**.

Use Left and Right to filter by All, Running, Saved or Recent. Ctrl+F searches names and paths.
Click to select, double-click or press Enter to open. F5 refreshes the list.

- **n** creates a session. **Ctrl+S** starts Save As. **F2** renames the selected session.
  In a form, Ctrl+S saves and Esc returns to the list.
- **Ctrl+W** closes a running session. Delete on a saved session asks for confirmation.
  Delete on a recent path only removes it from the list. Ctrl+P prunes missing paths.
- **Ctrl+O** opens a local folder. **Ctrl+H** connects to a host. In an SSH workspace,
  **Open folder on HOST…** in the File menu starts beside the current remote folder.

**Sessions (Alt+I)** also has Previous and Next, separate windows, terminal sessions,
jobs, alerts and the Linux connection center. The old new-session and management
mnemonics still open the corresponding views in the same dialog.

Opening a local folder from a named session parks that named session unchanged and opens the
folder in its automatic `folder-*` session. This also preserves a disconnected or connecting SSH
reopen target.

**Running sessions.** Choose a running row with Alt+O, click its tab, or press
Alt+Shift+PageUp/PageDown (`session prev` / `session next`). On screens at least 12 rows tall, the
session manager and open workspaces share the second row with the plugin buttons.
A cyan edge marks the active session. Click **+N** to choose from all running sessions.
Shorter windows use a separate compact strip when space permits.
A star means unsaved edits. ▶ marks running jobs and ! marks alerts. Local, remote,
connecting, disconnected and separate windows have distinct icons. Narrow tabs omit the text.
Right-click a tab to see jobs or messages, or choose **Close session**. Check the
session name and any unsaved files before confirming. Esc cancels. `session running`
shows the full list. Sessions → Jobs and alerts (`session activity`) opens a job or
notice in its originating session. Switching parks the old workspace in this process:
its buffers, connection, running tasks and exclusive lock stay live. Alt+Q closes the
current session after confirmation, returning to the most recently used main-window workspace when available. This is not
crash recovery: save edits before exiting. In a regular launch, detach can keep server
terminals but not the TUI. For a replaceable display use the resident mode below.

**Resident workspace (Linux and Windows, opt-in).** Start with `robotou --resident` (optionally
followed by the normal folder, host, `--session NAME` or `--fresh` arguments).
This starts a background owner for the current profile and attaches this terminal.
Use **Ctrl+Alt+D**, `detach` or File → Detach display to leave **all** sessions
running, then `robotou --resume` in another terminal to continue. Check with
`robotou --resident-status`; it prints the display state, number of sessions and
owner PID, not buffer contents. Only one display can be attached. Resident workspaces do not accept additional live-editor
peers via `--session NAME`; use `--resume` instead. Another `--resident`
launch is rejected, not treated as a reset or as permission to replace the display.
Use Alt+Q to close the current session; closing the last session ends the owner.

The owner keeps unsaved buffers, cursor positions, connections and tasks in memory
after an intentional detach or a lost client. Disconnecting locks the shared vault
and cancels pending SSH password entry. Reconnecting redraws before reading input;
failed input is never replayed. The display endpoint is scoped to the account and
data directory: an abstract Unix socket on Linux, a local-only named pipe on Windows.
Only use a trusted account: other processes under the same account can reconnect.
On Windows use a VT-capable terminal (such as Windows Terminal). If the terminal
intercepts Ctrl+Alt+D, use File → Detach display or the `detach` command instead.
The owner inherits its environment at launch. This is **not** a disk backup: save
before reboot, logout that kills user processes, or stopping the owner. The regular
non-resident `detach` keeps only supported server terminals, as before.

**Encrypted editor drafts (Linux and Windows, opt-in).** Independent of resident mode.
Create an independent random key **once**, outside your projects, then set its absolute
path before starting the TUI or resident owner. Keep the key private and backed up
separately; losing it makes existing checkpoints unreadable. Do not use a password,
SSH key or vault key.

**Linux:** use a regular file owned by you, exactly 32 bytes, with no group or other
permissions (e.g. mode 0600).

```sh
# Once only; noclobber protects an existing key.
(umask 077; set -C; head -c 32 /dev/urandom > "$HOME/.robotou-draft-key")
# Each launch, including after a reboot:
export ROBOTOU_DRAFT_KEY_FILE="$HOME/.robotou-draft-key"
robotou --session work
```

**Windows:** use PowerShell on the same machine and account that will run robotou.
The file on disk holds a Windows DPAPI-protected random key, not raw key bytes.
Use absolute drive paths for the key and profile, not UNC paths or symlinks.
A copy of this file alone
cannot restore the key if you lose access to the Windows user profile and its DPAPI keys.

```powershell
# Once only. CreateNew refuses to replace an existing key.
Add-Type -AssemblyName System.Security
$path = Join-Path $env:LOCALAPPDATA 'robotou-draft-key.dpapi'
$key = New-Object byte[] 32
$rng = [Security.Cryptography.RandomNumberGenerator]::Create()
try {
    $rng.GetBytes($key)
    $purpose = [Text.Encoding]::ASCII.GetBytes('robotou/editor-draft-key/v1')
    $wrapped = [Security.Cryptography.ProtectedData]::Protect($key, $purpose, 'CurrentUser')
    $file = [IO.File]::Open($path, 'CreateNew', 'Write', 'None')
    try { $file.Write($wrapped, 0, $wrapped.Length) } finally { $file.Dispose() }
} finally {
    [Array]::Clear($key, 0, $key.Length)
    $rng.Dispose()
}
# Each launch:
$env:ROBOTOU_DRAFT_KEY_FILE = Join-Path $env:LOCALAPPDATA 'robotou-draft-key.dpapi'
robotou --session work
```

The key is not stored in session JSON. Checkpoints under `data/drafts` contain
encrypted text, relative filenames or untitled tab numbers, and cursor positions. This protects a copied
checkpoint, not against processes that can read your key or access the running UI.

Reopen the same profile, session ID and local root (renaming the session is fine).
**File → Recover editor
drafts…** (`session recover`) lists the sources and proposed destinations. Confirm
to open unsaved `.recovered` copies; Ctrl+S creates a new file, never the original.
Untitled drafts are numbered separately, e.g. `untitled-1.recovered` in the workspace
root. If a name is taken the review shows another available name.
Esc preserves the checkpoint; **Discard saved drafts…** (`session discard-drafts`)
asks before deleting it. While a previous checkpoint awaits review, new checkpoints
are paused. Saving or discarding all edits, or confirming a normal session close,
clears the current run's checkpoint. A rename keeps the same checkpoint. Save As,
deleting and reusing a name, and changing the workspace root do not transfer it.
Review pending drafts before deleting a session: deleting its JSON does not erase
an encrypted checkpoint, but a new session cannot recover it by reusing the name.

Checks run roughly every two seconds, not at every keystroke. This is best-effort
crash recovery, not a substitute for saving before shutdown. It covers edited
untitled tabs and dirty local editor files inside the workspace with printable
UTF-8 paths (64 buffers, 4 MiB total). Unedited blank tabs, plugin panes, commands,
terminal output and vault state are excluded. Like any editor backup it may contain
sensitive text you typed into a project file. Nothing is restored automatically.

**Remote drafts (Linux and Windows, separate opt-in).** To include unsaved edits to files opened
from a remote workspace, also set `ROBOTOU_REMOTE_DRAFTS=1` before starting the TUI
or resident owner. This stores encrypted copies of remote text on the local machine.
Reopen the same profile and session with the same SSH target, destination, remote root
and path style. This identifies the configured destination, not a host-key fingerprint.
Once the workspace is open, review works even if connectivity drops. `session recover`
shows each host path and the proposed **local** filename in the underlying local project.
Confirm to open unsaved copies. Ctrl+S creates local files only. Recovery neither uploads
nor updates the SSH cache or pending sync journal. Already saved but unsent changes
remain managed by remote sync. Unnamed tabs in remote workspaces are not included.

**Single instance (Linux, Windows and macOS, enabled by default).** Set `single_instance = false`
in `[workspace]` in config.toml to opt out. The environment variable `ROBOTOU_SINGLE_INSTANCE`
overrides this setting (`0` disables routing, `1` enables it). Subsequent launches under the same user and profile route a folder,
host or `--session NAME` to the running workspace. A bare launch keeps the current workspace and restores the desktop window.
If the first instance uses the TUI, switch back to its terminal to interact. A reset
(`--fresh`), a named host override or a busy modal interaction is refused, not replayed.
If used with `--resident`, routed opens are refused while detached; use `--resume`
first. The owner exits with its last workspace. With routing disabled, launches retain
the usual independent-window behavior and Linux named-session peer support.

**Separate windows.** Choose **Sessions → Show workspace in a separate window** on Linux
or Windows. Linux needs a graphical desktop and a terminal emulator. Windows opens a
new console. The original process keeps ownership of the workspace and its unsaved
edits, terminals and plugins. Wait for the new display to connect. During startup
the menu lets you cancel. If startup fails the workspace remains in place.

The main window switches to the previous available workspace. A ↗ marks a workspace
shown elsewhere. Click its tab to bring it back. If all workspaces are in separate
windows, click the main view or press Enter to return its workspace. Alt+Q or
**Sessions → Return to main window** in the separate window returns that view.
If the main window is busy, the separate window stays open. Finish the pending
action in the main window and try again. Closing the external terminal leaves
its workspace running in the background.
Switch workspaces in the main window. Keep the main process running and save work
before closing it. Disconnecting a resident display also closes its auxiliary displays.

Recent and named-session rows include compact save age and open pane/file counts when a saved
session is available. Missing local folders are marked `[missing]`. The bottom status bar shows the
active named session; automatic `folder-*` workspace sessions are omitted.

Removing the last automatic workspace from Recents also clears its automatic startup selection.
A named session for the same folder and the saved layout remain available.
Use `robotou .` for the shell’s directory. Use `robotou --session NAME` with the current name after a rename.
Inside Robotou, relative paths in `workspace open` use the local workspace. New terminals follow its folder.

Automatic `folder-*` sessions are one per local or remote folder, so each folder's tabs, open
files and panels come back when that folder is opened again. A session saved under a name instead
**follows the window**: `workspace open`, `remote open`, and `remote close`
keep that name and make it remember the new local or remote place. Picking a **recent**
folder or host instead opens its own workspace; it cannot retarget the last named session.

Switching saves the layout of the workspace you leave.
Replacing a workspace in place still asks about unsaved files. `robotou <folder>` starts in a
local folder. `robotou host:path` and `robotou user@host:path` use the same remote-open path as the
in-app command; an empty path (`user@host:`) means the host account's home folder, and bracketed
IPv6 is accepted (`user@[2001:db8::1]:/srv/app`). An existing local path wins when it contains a
colon, Windows drive paths such as `C:\\work` are always local, and UNC paths are local.
A plain `robotou` restores the open sessions and selects the last workspace. `robotou --session <name>` starts with a named
session (a new name is saved as it starts, so Tab offers it in another shell while it runs). When
another running robotou has the last session open (including one parked behind its remote
workspace), a plain `robotou` opens the current folder's session instead, says so in the status
line, and leaves the last session as the one to start with later. `robotou --fresh` falls back the
same way and starts that folder's session fresh, leaving the busy last session as it is. A folder
that is open elsewhere is refused. A pure `robotou --session NAME` can instead attach to the live
view described below when supported; other busy-session starts are refused. Each refusal ends with
a hint.

On Linux, a second process run by the same user with exactly `robotou --session NAME` can attach to
the first local window's live session when this feature is supported and that original local session
is still active. It shows and edits the original window's unsaved text. Press F6 for the next
supported open file; supported files are at most 1 MiB. During a switch, check the target name
at the bottom. Input waits for the target. If switching fails, queued typing and paste are ignored
rather than inserted in the wrong file. Esc resumes local editing of the original draft; it does
not restart synchronization. Save in the original window. Incoming edits
reset that window's local undo history. Alt+Q leaves only the peer view. Before closing after a
conflict, refusal, or disconnection, press Alt+Q and choose **Copy draft**. Check that you can paste
outside robotou before leaving; an internal-only clipboard will not survive exit. Enter on the
default **Stay** or Esc returns to the draft. If an update check loses its
connection, the view retries once with the same original window. It never automatically resends
an edit whose result is unknown. This is a local same-user feature, not multi-device collaboration.

**Host-managed collaborative editing (experimental).** For a view that outlives the first
window, use `collab` instead. Start it on each device, using the same SSH account, absolute
project directory, collaboration name and relative file. For example:

```sh
# First device
robotou collab work dev@box:/srv/project src/main.rs --device desk
# Second device
robotou collab work dev@box:/srv/project src/main.rs --device laptop
# On another device, continue the most recent edit in this project and collaboration.
robotou collab work dev@box:/srv/project --resume --device laptop
# Or directly on box, as the same user
robotou collab work /srv/project src/main.rs --device console
```

**Continue on another device.** Use `--resume` in place of the file after the host has accepted
an edit. The same absolute project root and collaboration name select the last edited file.
When the draft version still matches, typing continues at the character position sent with
that edit. If the file changed, the new view starts at the top. Opening a file, moving the
cursor, polling and saving unchanged text leave the bookmark alone. A failed disk save
can still leave an accepted edit in the shared draft. Check the save indicator.

The host keeps up to 64 project and collaboration bookmarks in memory. After a restart,
v0.10.2 rebuilds bookmarks from the latest unsaved draft in each collaboration.
An edit adds a character offset to the existing SSH request. Resuming uses one extra read
on `collab-progress-v1` hosts. No new accounts, ports or periodic requests are needed.
Use an explicit relative file on older hosts, if no bookmark remains, or if the file was removed.
Older clients can update the shared file without providing a cursor. Regular SSH editor layouts are shared separately. Terminals and settings stay local.

The project host needs a running or startable robotou server supporting `collab-v1`.
Use a known SSH host with noninteractive login. There is no new listening port, account or
permission system. `--device` is an optional label (1–64 ASCII letters, digits, `_` or `-`), not
a credential. Without one, this invocation gets a random label. The count includes labels seen
in the past 30 seconds on this document, not necessarily still connected. **F2** shows the labels
and your own device; use ↑/↓ to scroll and Esc to close. Older hosts can show counts only.

**Ctrl+O** browses the host project from the active file's folder. Type to filter, ↑/↓ select,
Enter opens a folder or file, Backspace deletes a filter character or goes up, and Esc cancels.
The browser lists up to 512 entries per folder and skips links and special files. **F6** cycles
through up to 16 files opened by this view, retaining each cursor. Other devices stay on their
own files. A switch waits for edits to synchronize, then loads the target's current draft. If a
switch fails, check the original filename and press Esc before resuming input. A rejected save
interrupts a pending switch so you can review the original file. If a new host generation lacks
your previous unsaved draft, copy the old text from the stopped view before leaving. Each file must be
an existing UTF-8 regular file up to 128 KiB. Use `/` between file path components. This is
separate from the `--session` workspace and its lock.

The host daemon shares unsaved text, not the cursor, selection, terminal or keyboard. **Ctrl+S**
saves the displayed text on the host, from any device. If another edit wins the race, review the
combined text before pressing Ctrl+S again. **Alt+Q** leaves just this view. A draft marked
**Not saved** can survive client exits and daemon restarts. Before acknowledgement the host
writes the current draft, version, base file identity, edit position and recent receipts together.
The v0.10.2 host stores this record in plaintext. Newer hosts encrypt it and migrate valid
v0.10.2 records at startup. Only the latest unsaved draft is retained. Save before downgrading.

The host generates `collab-recovery-v2.key` inside its private server directory. On Unix the key
is restricted to the owning user. Anyone who can read both the key and the recovery file can
recover the text. Protect backups accordingly. A missing key or damaged record prevents that
draft from being overwritten. Save before restarting a host with a temporary server directory.
On recovery, conflicting disk changes block saving. Saving removes the recovery file.
Ordinary `server stop` refuses unsaved or busy drafts. The explicit
`server stop --discard-drafts` ends terminal sessions and deletes **all** draft recovery files.

During a polling outage, keep typing in the current view. Offline edits stay in this process's
memory. Robotou retries reads automatically. **Ctrl+R** requests an earlier retry. It verifies
the same host draft generation before synchronizing your local changes. Save explicitly after
reconnecting. Offline Ctrl+S does not authorize a later write.

Robotou can combine edits to separate parts of a draft, even when whole lines move down
or up after insertions or deletions. For example, one device can add a heading and a footer
while another edits the paragraph between them. Unchanged lines identify where the edits
belong. Repeated lines such as blanks and braces can anchor edits if all their
occurrences survive in order on both devices. The line-based merge stops on
ambiguous repetitions, reordered anchors or an edit to a deleted line.
Check the result before saving.

If the connection fails before an edit or save can be sent, Robotou reads the host draft on
reconnect and merges compatible edits. Review the result before pressing **Ctrl+S** again.
If the reply was lost, **Checking last write** means you can keep typing while Robotou
reconnects and checks the outcome. It never resends the uncertain write. A host with
`collab-receipts-v1` keeps receipts for the last 128 successful tracked writes per document
in memory. Unsaved drafts also retain receipts as of their last checkpoint. Receipts contain no file contents. Once the host confirms the write, Robotou resumes
synchronization and checks for changes made by other devices.

If the receipt is unavailable, the host is too old to confirm the write, edits overlap
ambiguously, or the file conflicts with disk, synchronization stops. Use **Alt+Q → Copy draft**,
verify your copy outside Robotou, then rejoin to check the host. After a disk conflict, preserve
both versions before reconciling. If the on-disk file exactly matches the shared draft, rejoining
recognizes it as saved. Otherwise the host keeps the conflicted draft and refuses to overwrite
the file.

`--session NAME host:path` is also accepted: the named session starts normally, then opens that
remote folder and follows the window as usual. A direct remote operand without `--session` first
starts the current local folder's automatic session exactly as `robotou .` does, then performs the
same remote open as `remote open host path`. Therefore that local folder session must not already be
open in another robotou; use `robotou --session NAME host:path` when it is. The explicit operand
wins over a remote reopen saved in the starting session. `--fresh` resets the starting local or
named session before the remote open; it does not separately reset the destination's automatic
session. The recent list is kept in `<data>/recent.json`.

Named sessions cannot start with the reserved `folder-` prefix. Names are unique without regard to
ASCII letter case on every platform; if old files differ only by case, robotou reports the ambiguity
instead of choosing one. `session load` uses the same safe workspace switch as opening a folder: it
asks before losing unsaved changes, saves the session being left, changes the working folder,
restarts language servers, and reopens a saved remote workspace. A local-only session is refused
before the current workspace is left unless its root is an existing, readable directory; a
remote-backed session still loads and uses a valid local fallback while reconnecting.

**Session identity.** A saved session has a random 128-bit `session_id`, independent
of its display name, runtime tab and host. A normal save, rename (including just
letter case), `--fresh` layout reset or named-session folder change retains this ID.
`session save <new name>` forks the layout with a different ID. Use it instead of
copying session JSON by hand: duplicate IDs suspend encrypted draft recovery.
Older v1 files remain readable; opening a valid session under its write lock or
renaming it upgrades it in place. Listing alone does not change legacy files.

A running robotou owns its current session (and a local session parked behind a remote workspace)
with an OS file lock named from the lowercase session identity, so every case spelling and a
not-yet-created destination share one lock. Other robotou processes refuse to rename, delete, prune,
or concurrently open that session. Session contents use atomic sibling-file replacement. A separate
short-held registry lock serializes changes to session filenames, recent workspaces, and
`last-session` across app and CLI processes.

Outside the UI, `robotou session list [--json]` lists saved sessions with their save age, pane and
open-file counts, local folder, and remote target/root. JSON also includes `session_id`
when assigned. `robotou session rename <old> <new>` and
`robotou session delete <name>` manage them. `robotou session prune [--json]` previews local folders
confirmed absent while their parent is readable. `robotou session prune --yes` deletes the current
eligible set at the time that command runs; it is a fresh scan, not a promise to reuse an earlier
preview. It never prunes remote-backed sessions and keeps entries on permission or I/O errors. The
in-app `workspace prune` command binds confirmation to exactly the shown identities, then rechecks
each one while locked and deletes only those still eligible.

### Files panel

The first row is the workspace root, locally and over SSH. Home selects it.
Backspace selects the containing folder and stops at the root. Folder pickers can still browse up.
Use ↑/↓ to choose an entry and ←/→ to fold or expand a folder.
Enter or a double click opens a file or toggles a folder. F5 refreshes the tree.
Space marks or unmarks the chosen entry and moves down; Shift+↑/↓ extends the marks in
either direction, Ctrl+A marks the shown entries in its folder, and Esc clears marks. Ctrl+click
toggles a mark and Shift+click marks from the selected entry. A plain click clears marks; pressing
a marked entry can instead drag all marked entries, and releasing without dragging clears them.
Marked rows have a `✓`, and the panel title counts marks even inside folded folders.
The workspace root cannot be marked. Marks follow their paths through
refreshes and are not saved in the session. Enter opens all marked files
(folders are skipped, and more than 20 files asks again).

With marks, Delete, `m`, `d`, dragging and the right-click menu act only on the marked entries;
right-clicking an unmarked entry clears the marks and acts on that entry. A marked folder takes
everything below it, so marked children are not operated on twice. Delete is still pressed twice,
but asks once for the whole set and checks every entry for unsaved or unsent text before deleting
any. Move and download ask for one destination folder. Transfers run one file at a time; ordinary
failures do not stop later entries, while a lost connection or Esc stops before the next file. The
final message separately counts copied, skipped, failed and not-started files, and unsuccessful
marked roots stay marked.

The tree follows what changes on disk by itself: a file made, removed or renamed in a
folder it has read shows within a second or so, here and in a remote workspace (where the host's
robotou server watches); a build writing thousands of files reads the open folders again at most
once a second. Open files follow too: one changed on disk (or on the host) is read again in
the editor when it has no unsaved changes, cursor kept; with unsaved changes it is left alone and
the status bar says so once (in a remote workspace, saving then finds the host's change and asks).
The git panel and the tree's change marks refresh with what changed (git's own index excepted,
which `git status` rewrites). `[files] watch = false` turns this off for a very large tree (F5 then reads it
again by hand). If the watch stops, the connection to a host dropping say, it is tried again
after 10 seconds (then less and less often while it keeps failing, up to every 5 minutes) and the
tree read again once it runs. `h` (`files hidden`, or View → Show hidden files) shows the hidden files too, what
`.gitignore` leaves out (`target/`, `node_modules/`, …), and hides them again. `files dotfiles`
independently hides or shows dotfiles (shown by default); `.git` stays hidden. Use the root
or blank-area menu for both filters, refresh and Collapse all. Local sessions keep the choices.

**Paste from this computer.** Copy files, folders or a mixed selection in your file manager.
Select the destination folder in Files, then use Ctrl+V or right-click **Paste**.
A local workspace copies the items. An SSH workspace uploads them to the selected host.
The sources stay in place. Conflicts use the usual transfer prompt.

If the terminal cannot read the desktop file list, paste absolute paths or local
`file://` URLs, one per line, using the terminal's paste action. For a remote target,
review the list and host before approving the upload. Esc cancels.

In Files, Ctrl+Shift+C copies the absolute path. **Copy path** also offers relative paths,
names, stems, parent directories, shell quoting and, on a host, SSH paths. Marked entries
produce one path per line. Alt+Enter shows properties. Ctrl+C copies local paths to the
app's file clipboard; Ctrl+V in a destination folder reuses the transfer and conflict controls,
including across sessions or uploading to a host. Ctrl+X cuts the selected entry or
marked roots for a move **within the same workspace** (local or remote). The marks
clear so you can select a destination folder. Ctrl+V moves a single entry directly;
for a group, review the sources and destination, then confirm. Esc in the confirmation
keeps the clipboard. During the move, Esc stops after the current entry. Successful
moves clear their marks; conflicts and unstarted entries remain marked for review.
If several sources would have the same destination, move them separately.

To **copy between remote workspaces**, mark the sources, press Ctrl+C, switch to
another live remote session in the same TUI, select a folder and press Ctrl+V.
Check both host names and paths before confirming. Keep both sessions open. The
source is read from the host, not the editor cache; save and sync selected files
first. Both hosts need support for scoped folder transfers. The client relays one
file at a time in memory, without staging a local copy or deleting the originals.
Conflicts use the usual transfer prompt. Esc or cancellation stops further work;
already committed files stay in place. Overlapping roots on a known common host
are refused. For remote-to-local copies, use Download (`d`).

Two keys copy files between this machine and the workspace, which matters most in a remote
workspace (the copy then goes through the host's robotou server):

- `u` (`files upload [--overwrite] <local file-or-folder>`) copies a file or whole folder from
  this machine into the selected folder, or the selected file's folder. In the palette path list,
  mark files and folders with Insert or Ctrl+Space; Enter transfers only the marked roots, not an
  unmarked highlighted row. Tab or Right enters a folder instead of selecting it;
- `d` (`files download [--overwrite] [local path]`) downloads the selected file or folder. With
  marks it downloads the deduplicated marked roots, including folded folders, into one local
  destination container. Only an unmarked single file keeps the existing explicit target-path
  syntax. Even one marked file uses container semantics and keeps its basename.

Folder structure and empty folders are preserved, including hidden and ignored files. An existing
destination directory is merged: unrelated entries remain, missing subdirectories are created, and
ordinary file conflicts are decided individually. `.git` subtrees, selected symbolic links,
junctions and special files are not followed or copied; the result reports them separately. A
normal file or folder selected through a linked parent is resolved once at the selected path, but
links found inside that tree are still excluded.

A transfer inventories before writing, with limits of 100,000 entries, 256 levels and 32 KiB for a
relative path, then copies one file at a time (up to 256 MiB per file). Hitting an inventory limit
fails or reports the unscanned remainder rather than silently treating a partial listing as the
whole tree.

When an ordinary destination file exists, a conflict box shows the source and destination and
offers **Overwrite**, **Skip** and **Cancel**. Cancel has the initial focus and “apply to all
remaining file conflicts in this job” starts unticked. Applying Overwrite or Skip to all affects
only this transfer's later ordinary file conflicts; type mismatches and protected or changed
targets are still checked. Cancel stops before the next file and keeps copies already completed.
`--overwrite` starts the same job-local overwrite policy, with the same safety checks.

If a connection drops after a write may already have committed, the result says **outcome
unknown** and stops; inspect the destination before retrying instead of assuming either success or
failure. A host whose robotou server does not support folder transfers is refused before copying;
run `remote server install` to update it and start the transfer again.

New entries, renaming and moving work the same way, locally and on a host, and never replace
anything already there:

- `n` (`files new_file <path>`, or `+` on the title row) and `N` (`files new_folder <path>`,
  `+/`) prefill the selected folder. At the workspace root, type just the name and press Enter.
  A new file opens automatically.
- F2 (`files rename <path> --to <name>`) puts the entry and its name on the command line to edit.
- `m` (`files move <path> --into <folder>`, `.` for the top) moves the selected entry. Dragging a
  file or folder onto a folder (or onto a file, for its folder) marks the folder green, and the
  drop puts the move on the command line: Enter moves, Esc leaves it.

Delete, pressed twice, deletes the selected file or folder for good, with everything in it: there is
no trash. The first press says what would go; holding the key down does not count as the second. A
link is deleted, not what it leads to, and `.git` is refused. Nothing is deleted while a file there has
unsaved changes, or changes that have not reached the host. Open files of a deleted entry close. A host
whose robotou server is older needs `remote server install` first.

A file open in the editor follows when it (or its folder) is moved or renamed, so a save goes to
the new place. This works in a remote workspace too, also with unsaved text and changes that have not
reached the host; while a file there is being fetched or saved, the move is refused: try again in a
moment. A database opened in the DB box does not follow: connect to its new path. When robotou still
has unsent text of an earlier file with the new name, it keeps it as `<name>.robotou-kept`, on this
computer.
Resting the pointer on an entry shows its path from the top and its git state.

### Jupyter notebooks

Open an nbformat 4 `.ipynb` file in Files to see its cells. Opening a file never
runs it. Markdown, code, execution counts, text, tracebacks and PNG/JPEG previews
appear in the editor. Rich HTML and JavaScript outputs stay inactive. Invalid or
older notebooks open as ordinary source files.

Try an example below, or open an empty `.ipynb` file and press **n** to create
its first code cell. The notebook metadata selects a local runtime. Press **l**
(lowercase L) or click the kernel name. Use the arrow keys, Enter to choose and
Esc to cancel. Switching ends the current process and keeps cell contents and
previous results. Save with Ctrl+S to persist the new kernel.

| Example | Local runtime | Palette command |
| --- | --- | --- |
| [JX](../examples/jx.ipynb) | `jx repl` on Linux, tested with JX 0.14.0 | `notebook jx` |
| [JavaScript](../examples/node.ipynb) | `node` with CommonJS and Promise results | `notebook node` |
| [Python](../examples/notebook.ipynb) | `python3` or `python` on Windows | `notebook python` |

Put the executable on PATH or set `ROBOTOU_JX` to the absolute path of your JX
binary. JX runs one REPL submission at a time. Finish multiline definitions in
the same cell. Incomplete input resets the session. JX cells use the built-in JX highlighter. Only execution requires the JX runtime.

| Task | Keys in cell view |
| --- | --- |
| Select a cell or scroll long output | Up / Down or PgUp / PgDn |
| Edit the cell, then return to cell view | Enter or double-click, then Esc |
| Insert code or Markdown below the selection | n or m |
| Run a cell, or run and advance | r or Shift+Enter |
| Run all code cells in order, stopping on error | a |
| Stop the interpreter and discard its variables | x |
| Clear the selected output or delete the cell | c or Delete |
| Edit the underlying JSON and return | s then Esc |
| Save changes including results | Ctrl+S |

The toolbar and context menu also offer notebook actions. Use `notebook run`
or `notebook all` from the command palette. Review the confirmation before
running code. Each tab uses a local process in the notebook directory with your
account's permissions. Run only trusted code. Variables and functions persist
until the kernel stops. Press **x** before rerunning declarations to start fresh.
A cell has 120 seconds to finish. Results appear after each cell.
The Python and Node.js adapters limit captured output to 512 Ki characters per
cell. The JX adapter stops on excessive output (512 KiB per stream).

Robotou invokes these interpreters directly. It does not start a Jupyter server
or execute arbitrary kernelspec commands. The Python adapter supports
`print()`, `display()`, final expressions and Matplotlib when installed.
IPython magics, widgets and interactive input are unsupported. SSH notebooks
can be viewed, edited and saved. Only local notebooks can run.

### Quark Drive

Enable **Quark Drive** in `plugin builtin` or **Settings → Add-ons**.
Open **File → Quark Drive** or run `quark`. Scan the code with the Quark app and
confirm on your phone. The drive opens automatically. Esc cancels sign-in.
If space is limited, enlarge the terminal to the dimensions shown.
The plugin replaces expired codes while waiting for confirmation.

The bundled plugin uses an unofficial web API. The Linux client needs Python 3 and
requests (the `python3-requests` package on Debian and Ubuntu).
The client saves the session after confirmation and updates it when Quark renews it.
Keep the local profile's `quark/session.json` private. It is unencrypted, with file
mode `0600`. Robotou does not send it to SSH hosts.
The plugin checks an idle session every five minutes. Unmount any manual F6 mount before disabling.
Disabling the plugin or exiting stops keepalive. A valid session skips the scan next time.

**Client transfers.** Use the buttons in the drive window or right-click a row.
Press **u** to upload one local file into the open cloud folder. Press **d** to download
the selected file or folder to this machine, even in an SSH workspace.
Choose a local folder or type or paste a path. Enter opens the path. For downloads,
choose **Download here**. Check the paths and press Enter again to confirm.
Existing files are kept. Each transfer is limited to 256 MiB.
Use Ctrl+F to filter by names starting with a shortcut letter. Esc clears the filter.

Uploads run in the background and show bytes sent. Esc cancels the transfer.
If no more bytes are sent for 90 seconds, the client stops the stalled upload.
Refresh with F5 before trying again since Quark may already have accepted the file.

**Workspace mount.** On Linux, press **F8** or click **Workspace mount**.
Check the host and destination, select **Mount .drive read-write** and press Enter.
F8 also offers to unmount. This choice applies to the current workspace connection.
The plugin creates or reuses
`Robotou/<workspace name>` in Quark and mounts it read-write at `.drive` in the
active workspace. The rest of your workspace stays local. In SSH workspaces
the mount is on the host. **Workspaces with the same directory name share files**.
Connect only to trusted hosts. The Linux FUSE and SSH requirements below apply.

Check the Quark Drive window title for the mount state, host and path. The
Files root determines the location. Changing directories in a terminal leaves
it unchanged. Automatic SSH mounts use the same server connection as Files.
Robotou verifies the directory through Files and checks for FUSE with
`stat -f -c %t` on the host. Keep `/usr/bin/setsid` (util-linux) available
so the helper can detach on SSH connection loss.

Apps and plugins can access `.drive` with ordinary workspace file permissions.
To keep the mount and compatibility link out of Git, add `/.drive` and
`/.robotou-quark-*/` to the project's root `.gitignore`.

For x86_64 SSH hosts running linux.10 through linux.18, the Linux preview
can send a small FUSE helper over the existing SSH connection. Python 3
verifies it and starts it in a private temporary directory under `/tmp`.
The executable is removed after startup. The installed server stays unchanged.
Quark credentials remain on the client.

When the helper is unavailable, Robotou uses the host's installed helper.
On linux.10 through linux.12 this requires Python 3 and an unused `.drive`
name for a temporary link inside the workspace. Files shows the verified
link as a folder. Older helpers may reject timestamp changes.

Use `mkdir .drive/test` and `touch .drive/test/empty` to create a folder
and a zero-byte file. Explicit timestamp changes last for the current mount.
Robotou checks the cloud listing after a write and never repeats a create
request just because the new item has yet to appear. For an I/O error,
check workspace notifications for the operation and the reason.

Automatic mounting is off by default. To mount on sign-in across workspaces, enable
**Settings → Add-ons → Mount Quark Drive at .drive** or set
`auto_mount = true` under `[addons.quark]`. Explicit settings are preserved.
Changing workspaces or disabling the plugin detaches the automatic mount.
Robotou leaves a nonempty directory or symlink alone. If mounting fails,
fix the reported issue and press **F5** in the Quark file list to retry.
F5 checks that the workspace can still open the directory and keeps a healthy
mount attached. Unmount and remount with F8 to refresh
the snapshot after changes from outside the mount. Unmount
before moving, renaming or removing the mounted root or its parent.

**In-app access.** Local and SSH workspaces use the same drive on the client.
Open **File → Quark Drive** or run `open quark:/docs/note.txt`. No system mount is required.
Enter opens folders and UTF-8 files up to 2 MiB. In the editor, Ctrl+S saves to Quark and
Esc goes back, asking before discarding changes. Saving checks the original revision and
moves the old file to `Robotou-Recovery`. On conflict the draft stays open. Copy your edits
before reopening the latest version. In the list, press n to create, Tab to switch between
a file and a folder, Enter to confirm, F2 to rename and F5 to refresh. Ctrl+S in the list
copies the selection to the workspace. Delete and Ctrl+R use recovery as described below.
Plugins can also use [Quark paths](#quark-plugin-files).

**Manage folders.** Press F7 to create a folder. Use F2 to rename it.
To move a folder and its contents, press Ctrl+X, open the destination, and
press Ctrl+V. Check the source and destination before pressing Enter. Esc cancels.
The pending move stays inside Quark Drive. Existing names are never overwritten.
Right-click or press Shift+F10 for the folder actions menu.

**Copy to a workspace.** Select a destination folder in Files, then open Quark Drive.
With a file selected, its parent is the destination. Type to filter and use Backspace
to remove a character or go up. Press Ctrl+S on a file or folder, check the destination
and press Enter to copy. Esc cancels. File collisions use the usual transfer prompt.

**Delete from the browser.** Unmount any manual F6 mount first. Press Delete
or right-click and select **Move to Robotou-Recovery**.
Check the name. Cancel is selected initially. Press Down then Enter to move the file
or the folder and all its contents to `Robotou-Recovery`. Esc cancels.
This still uses cloud space. Return to the same directory, including the drive root,
and press Ctrl+R to restore.

The client stages whole files in a temporary directory for a copy and cleans it up afterwards.
An SSH workspace receives only the selected content. Quark manages sign-in and
directory listings on the client. Edits to imported copies stay in the workspace.
Each copy is limited to 256 MiB, 512 entries including the selection and 32 levels
below it. Each listing can contain up to 20,000 entries and 16 MiB of metadata.

**Linux mount.** Select a folder in the Quark browser and press F6. Read-only is selected
by default. Choose **Mount read-write** to edit on the current host. In an SSH workspace,
choose **Share read-write** or **Share read-only** to
mount on both the local machine and this SSH host. Check the destination and press Enter.
Both Linux systems must meet the requirements below. Both use the same folder listing and
client cache. F6 unmounts both together. If either helper disconnects, both mounts end.
Only one host can hold a writer for a given file at a time. Close the writer before
editing from the other host. Remount after changes from in-app tools or external clients.
Once mounted, open `~/Robotou-Quark` on that host from any program.
Esc hides the status window. Reopen Quark Drive and press F6 to unmount or Enter to browse.
The target user needs access to `/dev/fuse` and a FUSE mount helper. The mount point is
created if missing. Existing directories must be empty, owned by the user and not writable
by others. Windows can use the copy workflow or target a Linux SSH host.

For SSH, install a matching `~/.robotou/bin/robotou` on the Linux host and use an SSH
configuration that can log in noninteractively. A separate SSH channel exposes the selected
subtree to that host. Share only with a trusted host. Only the client signs in.
The folder limits above apply to the whole mount. Remount to see external changes.
The client downloads each file on first read and caches it until the mount ends. Closing
the workspace or losing the channel ends the mount.

Write access lets programs running as the target user change cloud files. You can create,
edit, truncate and remove files, create directories and remove empty directories. The
client uploads on fsync, on closing a writer or before renaming a modified file. Close
writers before unmounting. Move files and folders between directories on the same mount
with your file manager or `mv`. You may rename items while moving them. Saved files
move in the cloud without a download. Editors can replace files using temporary siblings.
Case-only renames use a temporary sibling. A folder may replace an empty folder, which
is moved into recovery. A nonempty destination folder, a file/folder mismatch or a move
into a descendant is rejected. The client checks versions before replacement.
Cloud operations take multiple steps, so other devices may
briefly see the destination missing. Avoid editing the same file on multiple devices.

To recover a deleted or overwritten item, unmount with **F6** and reopen Quark Drive.
Enter the previously mounted cloud folder and press **Ctrl+R**. Robotou searches upward for
the nearest `Robotou-Recovery` folder. It lists files and folders from `old-` and `tree-` archives
newest first in local time, skipping empty archives. Type or paste part of a name or
date (like `2026-12-19`) to filter loaded backups. Use **PgUp/PgDn** to change pages.
A `+` after the page count means older records remain. Select **Search older backups**
and press **Enter** to check the next batch. **Esc** cancels loading or clears the filter.
**F5** refreshes from the newest record and keeps the filter.
Press **Enter** to preview the destination. New archives record a fingerprint of the original
folder chain. Robotou selects the original folder when it can verify the chain, even if a folder
was renamed. Use **Down** to select the current folder instead. Press **Enter** to move the
backup or **Esc** to cancel. For older archives or a missing or relocated folder, open the
desired destination under the same mount root and press **Ctrl+R** there.
A name conflict keeps the current item and gives the backup
a name such as `notes (restored).md`. If the proposed name becomes occupied, refresh and retry.

To restore several backups to the current folder, press **Space**, click a checkbox or
**Ctrl+click** a row. Mark up to eight backups across pages. Use **PgUp/PgDn** or the wheel
to move between loaded pages. Loading older backups keeps your marks. **Ctrl+A** selects
or clears the current page only. If selecting the page would exceed eight items, your
selection stays unchanged. Changing the filter or refreshing clears all marks.
Paste a name containing spaces or use **Shift+Space** when typing.

Press **Enter** on a backup row to preview the marked items. Select a detail row to inspect its path,
then return to the first row and press **Enter** to confirm. Multiple versions get distinct
names in list order. Restore items individually to use their respective original folders.

During a batch, **Esc** stops after the current item. An error stops the batch too.
Completed moves stay in place. The remaining backups stay marked under the same filter.
Press **Esc** to dismiss the message, then **Enter** to review the remaining destinations.
In the list, **Esc** clears all marks before clearing the filter.

After an interrupted replacement, also check `pending-<timestamp>`
for the new version. For interrupted moves, check both directories for the original and
new names. For case-only renames or name collisions, also look for a temporary name beginning with
`robotou-move-`. Recovery copies are hidden from the mount and consume cloud storage.
If a save fails, copy the local draft shown in the warning out of temporary storage promptly
and check the cloud version before remounting.

### File preview and opening outside

#### Media in the Linux desktop editor

Open a file in the tree or use **Preview in editor**. Pictures use the existing image viewer.
Audio and video use a separate decoder process with the system library `libmpv.so.2`.
On Debian systems that provide the package, install it with `sudo apt install libmpv2`.
The application starts without the library and explains how to install it when needed.

- Video includes MP4, MOV, WebM, MKV and AVI. Audio includes MP3, M4A, AAC, FLAC, WAV, Ogg and Opus.
  Codec availability depends on the installed library. Local files play directly from disk.
- For a stream, choose **View → Open media stream…** or run `file stream`. Paste an HTTP or HTTPS
  media URL, including an HLS `.m3u8` URL, and press Enter. Use trusted streams only.
  The decoder can follow redirects and request segments from other hosts.
- A local M3U or M3U8 channel list stays offline until you open an entry. Choose a row with
  the mouse or ↑/↓ and Enter. Esc returns to the list. Relative paths stay within the list directory.
- On Linux, a compatible SSH server reads single media files on demand in blocks of up to
  512 KiB. Seeking requests the new position directly. A file replacement stops further reads.
  Older hosts use a temporary copy limited to 128 MiB or the server's lower read limit.
  Close the tab to remove it. Relative entries in SSH playlists stay on that host.
- Local and SSH HLS playlists support relative, unencrypted TS segments or a single MP4 init
  map followed by M4S segments. These are assembled before playback, up to 512 MiB total.
  SSH segments are limited to 32 MiB each. For live or adaptive HLS use a trusted stream URL.
  Playlists must be UTF-8, at most 256 KiB with up to 1,024 entries.
- Video rendering scales to the pane, up to 1920 × 1080. For interrupted HTTP transfers the
  player requests reconnects from the decoder. Press F5 to retry manually.

| Playback | Keyboard or mouse |
| --- | --- |
| Start or pause | Space, Enter or the play button |
| Seek when supported | ←/→ for five seconds, click or drag the timeline |
| Adjust volume | ↑/↓, mouse wheel or the −/+ buttons |
| Mute or unmute | M or click the volume indicator |
| Full screen | F or ⛶. Esc exits full screen first. |
| Playback speed | − or + in 0.25× steps from 0.25× to 4×. Press 0 or click the speed to reset. |
| Embedded audio and subtitles | A cycles audio tracks. S cycles subtitles. Zero means off. |
| Continuous playback | C or the continuous playback button. Off by default. Stops before a network URL. |
| Reload or leave | F5 or Esc |

Playback starts paused. Switching away pauses playback. After ten seconds hidden, the tab
releases its decoder. Returning reopens the media and attempts to restore the position on seekable sources.

**Preview image in terminal** is available from the file context menu and the action palette.
Use `file preview_image [path]` or Ctrl+click a PNG, JPEG or GIF path in terminal output.
Quote paths containing spaces. The viewer shows the first frame of a GIF.
Press F to fit, 1 for original pixels, + or - to zoom and arrow keys to pan. The wheel zooms
and dragging pans. Click the footer controls or press F5 to reread and Esc to close.
A right click closes the viewer.

The front end selects Kitty, iTerm2 or SIXEL from the terminal environment. A terminal
must report pixel dimensions for pixel output. Multiplexed terminals and unknown sizes
use text blocks without original-pixel mode. If auto-detection is wrong, set
`ROBOTOU_IMAGE_PROTOCOL` to `kitty`, `iterm2`, `sixel` or `text` before launch.
The viewer accepts up to 32 million pixels and 64 MiB of input. SSH previews are confined
to the workspace. Hosts advertising `image-preview-v1` return the visible portion in tiles for
files over 2 MiB. Older hosts with scoped file reads can send original files up to 16 MiB.
Use the desktop editor to view WebP and BMP.

In the files panel press Ctrl+Shift+F for **Find in files** or Alt+Shift+R for **Replace in files**. Both are
also on the right-click menu. They search the whole local or remote project, regardless of the
selected row or marks. Replacement opens a preview before anything is written.

`file preview [path]` opens a read-only text tab. In the files panel, use `p` or the right-click
menu; without a path, the command previews the file shown by the editor. The tab scrolls, Ctrl+F
finds, F3/Shift+F3 move between matches, Ctrl+C copies, F5 converts again, and Esc stops a conversion.
Preview tabs are left out of saved sessions.

**Preview in editor** opens the selected file in the editor’s own tab strip.
The compatibility command is `file preview_window [path]`. When started from Files it follows
the selection after a 150 ms pause. Use **Toggle preview following file selection** or
`file preview_follow` to pin the file or resume following.

On the desktop, preview and source share the same tab. Press **e** in Markdown or HTML to
edit the source. Reopen the preview to render the current draft. An unsaved buffer stays intact.
Click a relative file link, or select it with Tab or Shift+Tab and press Enter.
Images and local styles resolve relative to the document. A leading slash can address the workspace root.
Local absolute paths and file URLs must stay inside the workspace.
SSH preview assets must stay in the document's directory or its subdirectories.

Desktop WebViews run scripts by default when previewing local and SSH HTML files.
Press **j** or click **Disable scripts** or **Run scripts** to change this for the current tab.
Robotou supplies explicitly linked assets, including local `.js` and `.mjs` files.
Page scripts cannot fetch network resources or read files directly.
The [preview](architecture/desktop-workspace-ux-preview.png) supports buttons, form input, pointer drags and scrolling.
When you resize a pane or return to a tab, the scripted preview restores the last rendered
page scroll position and edits to ordinary text fields, checkboxes, radio buttons, sliders and single selects.
This is a temporary snapshot in tab memory (up to 8 KiB, 64 edits among the first 512 controls).
Password and file inputs and fields with autocomplete disabled are excluded. Refreshing, toggling
scripts or closing the tab clears it. Page scripts restart. Custom JavaScript state is lost.
Up to 32 nested scrolling containers share the snapshot budget. Restoration requires a unique
element ID and a matching tag, role and parent ID. Pages with over 4,096 IDs skip this step.
Press **Esc** after typing to restore the preview shortcuts. Embedded scripts receive synthetic events.
Native browser dialogs, downloads and actions that require trusted browser input remain unavailable.
Markdown, memos and mail keep page scripts disabled.

Press **i** in desktop HTML preview to request public HTTPS images in `img src` tags.
This sends a request to each image host. No redirects are followed. Plain HTTP and private addresses are blocked.

Use **Split right** or **Split down** on the editor toolbar or its context menu for another editing area.
The default keys are Ctrl+Alt+\ and Ctrl+Alt+-. The original tab keeps its unsaved buffer.
A recognized SQLite database opens in the DB plugin. SQL scripts and plain text use the editor.

In the TUI, `file preview_web [path]` opens the browser for supported files. Markdown and HTML start from the editor's current buffer, including unsaved
text. Accepted browser edits update that buffer and regenerate the preview; **Refresh** reads the
current editor text again. Only an explicit save writes the text file, using the same editor
admission and conflict handling as a TUI save. PDF uses the browser's native viewer.

If the editor changed, **Keep draft for now** (the default) or Esc returns to your browser text.
Use **Review editor conflict** to reopen the decision. Copy the draft before choosing to reload:
reloading replaces the browser text. Closing with unreceived changes defaults to **Keep editing**.

Only local resources discovered from the document are copied into its content service and rewritten
to opaque URLs. The scanner is intentionally bounded and fails closed on syntax it cannot map back
to exact source bytes. Inline CSS uses complete HTML5 attribute-context character-reference decoding with exact source-span mapping, including longest named matches, legacy names, multi-character values, and normalized numeric references. Literal ampersands that are not references retain their spelling. Review the bounded resource report when a composed HTML/Markdown/CSS document is incomplete. CSS inside `<style>` follows CSS rules rather
than HTML character-reference decoding, and HTML raw-text end tags must be syntactically complete. Web content has a
different loopback origin and capability from the trusted robotou controls. HTML scripts and internet
requests are allowed there. robotou does not forward its API token, credentials, or cookies and does
not grant arbitrary local-file access, but the user's browser can still apply its own ordinary
internet-site state. Closing, expiry, or a workspace switch revokes the preview authority; accepted
unsaved text remains in the editor.

Desktop-app editing and Office web preview are not available yet.

Remote binary web preview and its explicitly discovered assets use a bounded, versioned host-read
permit; the browser never receives or trusts the local cache path, and closing or switching the
workspace revokes the permit. Editable remote Markdown/HTML is opened in the editor automatically;
its current buffer supplies the root text while explicitly referenced assets are fetched through the
same scoped host authority on every regeneration. If that host authority is unavailable or denied,
the previous preview stays in place; robotou does not silently substitute cache files as asset
authority. A first request waits for an uncached host text file to finish opening in the editor before creating
the web session. Remote preview permits are read-only and bounded. Closing a session cancels further asset reads and rejects late publication; a read already inside the host transport may finish before its result is discarded. They are not copy-back authority. Remote save conflicts remain owned by the editor workflow: use `remote overwrite` or `remote revert` in robotou rather than granting host-write authority to the browser.

The following converter behavior describes **`file preview`**, not the script-enabled web preview:
HTML is laid out by robotou without loading scripts, network resources or other local files. PDF uses
`pdftotext -layout`, then `mutool`; Office text extraction uses `pandoc` or the `catdoc` family; archives
are listed with `unzip`, `tar` or `bsdtar`; image headers show the kind, pixel size and byte size.
Other binary files show what `file` says and a short hex dump. Output is cleaned of terminal control
characters and limited to 8 MiB and 60 seconds for the whole conversion. Conversion runs on a
remote workspace's host first; a configured converter is retried here before the built-ins. When
the host has no suitable tool, robotou fetches the file (up to the normal 16 MiB open limit), tries
this machine and says that it used a copy. Missing-tool messages name the useful packages and robotou
never installs one.

User-only `config.toml` can put a converter before the built-ins. The key is the extension, the
command is a list of words (not a shell line), and `{file}` is replaced inside each word:

```toml
[preview.foo]
command = ["foo-to-text", "--", "{file}"]
html = false # true means that the command prints HTML for robotou to lay out
```

`file open_outside [path]` asks the reachable desktop to open an allowed local file: PDF, Office
and OpenDocument files without macros, images except SVG, audio, video, plain text, Markdown or CSV.
A remote file is fetched first and opened as a read-only copy. Over SSH without a reachable desktop
it points to preview and download instead. HTML, unknown kinds, executables and scripts are refused.

### Git panel

With Files open on a roomy desktop, Git spans the area below Files and the editor.
The Agent stays full height. Drag the horizontal divider or focus Git and use
Ctrl+Alt+Shift+↑/↓ to adjust its height. Double-click the divider to reset it.
Alt+4 opens the terminal and moves Git under Files. Hiding the terminal restores the previous Git height.
Small windows and the TUI keep the side layout.

Drag the scrollbar in **Log** or **Changes** to move through the list.
On the desktop, small pointer movements scroll within a character row.
Refreshing the same rows keeps the thumb under the pointer.
Release the button to stop, even if the pointer has left the panel.

Alt+9 (or `git` in the top row) shows it: the log and the changes, a click on `log` or `changes`
in its first row (or Alt+←/→) switches between them. In the changes, Space marks or unmarks a
file and moves down; Shift+↑/↓ extends, Ctrl+A marks all shown files, Esc clears, Ctrl+click
toggles, Shift+click marks a range, and a plain click clears. Marked rows have `✓` and the title
counts them. `i` stages or unstages every marked file (or the selected file, folder or section
with no marks), Enter (or a double click) shows the diff, F4 opens the file, and `v` switches
between folders and a flat list. Space used to stage here; `i` is the equivalent action and is
also in the right-click menu. In the JetBrains preset Ctrl+K commits and Ctrl+Shift+K pushes;
Alt+K always shows shortcuts. Delete throws away every marked
unstaged change after one confirmation for the group; with no marks it acts on the selected
change as before. The file goes back to what the index has, and a new file is deleted. Successful
files lose their marks; failures stay marked and the result counts both. Marks follow paths and
the staged/unstaged side through refreshes. The commit log has no marks because none of its
actions takes several commits. When the panel is narrow, the log leaves out the age so the
subject stays readable. In the log, Enter (or a double click) opens the commit in the history box
(below). A right click selects the row under the pointer and opens the panel's menu for it.
Resting the pointer on a change says what kind it is; on a commit, its hash, author, age and
branches.

### Git history

Enter on a commit in the git panel, or `git history` on the command line, opens a box over the
screen. On the left is the commit graph with each commit's branches and tags, subject and age; on
the right is the chosen commit: its full hash, author, date (UTC), the whole message, and the
files it changed as a folder tree (a rename by its new path, against the first parent for a
merge). ↑ ↓ choose a commit. Tab (or Enter, or →) goes to its files, where ↑ ↓ choose, ← → fold
a folder, and Enter (or a click on the chosen file) opens the file's diff in that commit as a
read-only tab. `a` switches between every branch and tag and this branch only; `r` reads the
history again. Esc goes back from the files to the graph, then closes the box. It works the same
in a remote workspace, with git run on the host.

### Editor

The editor can keep several cursors. Typing, Enter, Tab, Backspace, Delete, movement (also with
Shift), copy, cut, paste, duplicate/delete line and comment run at all of them as one undo step.
Selections and cursors that meet are combined. The status bar shows the cursor count. Esc first
returns to the main cursor, then clears its selection as usual.

| Action | Key |
| --- | --- |
| Add the next exact match of the selection; without one, select the word at the cursor first | Alt+J |
| Remove the most recently added cursor | Alt+Shift+J |
| Add every exact match in the file | Ctrl+Alt+Shift+J (Ctrl+Shift+L in the VS Code preset) |
| Add a cursor on the line above / below, at the same display column | Ctrl+Shift+Up / Ctrl+Shift+Down |
| Add or remove a cursor at a cell | Alt+click |

A word started at the cursor matches whole words; an explicit selection matches exact text anywhere.
Matching wraps at the end of the file. Copy puts selections in text order, one per clipboard line;
without selections it copies each touched whole line once. A paste made from the same number of
robotou cursors distributes those copied lines; other pasted text is inserted in full at every
cursor. Plain clicks and jumps return to one cursor. Completion and parameter help use only the main
cursor and stay closed while several cursors are active. Read-only editors still allow adding and
moving cursors and copying. The SQL draft and Settings text editor use the same cursor keys.

### Lists and the mouse

In the list panes (Problems, Usages, Debug, Sessions, the 2FA tab's list and the mail panel and
folder tabs) a click selects an item, a double click does what Enter does, and the wheel moves
the selection. Sessions and the mail message list also use the files panel's marking mouse:
Ctrl+click toggles, Shift+click marks a range, and a plain click clears marks. A right click
selects the item under the pointer before its menu opens: in Problems and Usages `open`, in
Sessions `show`, `end…`, the job actions and `refresh`. In Problems, Usages, Debug and Sessions,
resting the pointer on a row cut at the pane's edge shows all of it.

### Right-click menu

A right click on a pane opens its menu at the pointer: in the editor cut, copy, paste, select all,
go to definition, usages, rename, quick fix, format, comment, undo and redo (a right click outside
the selection moves the cursor there first); in the terminal copy selection and paste, then its
session entries; elsewhere the pane's own entries. Files offers different actions for files,
folders, marked groups, the parent and empty space. The main menu retains `all actions…`;
object menus do not. Use → and ← to enter or leave Copy path. ↑↓ and Enter, an entry's letter, or a click run an entry; Esc or a click elsewhere
closes it. Shift+F10 opens it from the keyboard.

### Confirmations

Before something that loses work or ends what runs elsewhere, robotou asks in a box: quitting or
detaching with unsaved files, opening another workspace over them, closing a pane or an editor tab
with unsaved text (or a console with an SQL draft), installing, upgrading or removing a host's
server, and enabling a plugin. The box says what will happen and lists what it touches (files,
the server's path, what a plugin runs). **Cancel** is chosen at first, so an Enter pressed out of
habit loses nothing; ← → (or Tab) move between buttons. `y` goes ahead and `n` or Esc cancels;
a click on a button answers, and a click outside cancels. Pressing the same shortcut again (Alt+Q
twice) also goes ahead. Deleting in a list (sessions, mail, files) still asks in the list itself.

### Jobs

Work that takes a while shows in the status line as it runs: installing, upgrading or removing a
host's server, installing a language server, updating robotou itself (Help › Check for updates),
and copies, uploads, downloads, moves and deletes in
the files pane. The status line gives the newest one with its percent when the size is known, what
it does now and how long it has run, and "+N more" when others run too. A click there, or `jobs`
on the command line, lists them all with a bar each; ↑ ↓ choose one and `x` (or Delete) stops it.
A server install stops between chunks and leaves the host as it was; a group of file operations
stops after the one running now. A job that cannot stop safely says so. A job goes from the list
as soon as it ends; what it did is told in the status line as before.

### Copy and paste

Every pane shares one clipboard: text copied in the terminal pastes in the editor and back. It is
the system clipboard when robotou can open it. When it cannot (over SSH, without a display), copies
are kept for pasting inside robotou and also sent to your terminal with OSC 52. Windows Terminal,
iTerm2, kitty, WezTerm, Alacritty and foot put them on the clipboard of the machine you sit at;
inside tmux, set `set-clipboard on`. The status line says where a copy went.

In the terminal pane, drag over text to select it; releasing the button copies it. A double click
copies the word under the pointer, a triple click the whole row, and a click clears the selection. When the program in it uses
the mouse (vim, htop, tmux with `mouse on`), the drag goes to the program; hold Shift to select
instead. A program that selects and copies by itself (Claude Code, vim, tmux) sends the copy with
OSC 52; robotou takes it like one of its own and says so in the status line. Ctrl+Shift+C copies
the selection and Ctrl+Shift+V pastes the clipboard; the program sees neither. Pasting with your terminal's own paste also works, and the right-click menu has copy
selection and paste.

**Ctrl+click an image path** in terminal output for an [image preview](#file-preview-and-opening-outside).
Desktop previews use editor tabs. The TUI can display PNG, JPEG and GIF in the terminal.
When a program captures the mouse, use Shift+drag to select the path first.
Use a path inside the SSH workspace for a remote image. An attachment label such as
`[Image #1]` alone carries no file path.

Ctrl+click on a URL in the output opens it in the browser; on a file a compiler or a test named
(`src/main.rs:12:5`, `app.ts(3,14)`, `"/x/y.py"`) opens it in the editor at that line. A
relative path is taken from the shell's current folder (in a remote workspace, from the
project's root on the host). Resting the pointer on one says so. `term clear` (the right-click
menu's clear, `d`) empties the screen and the scrollback and lets the shell show its prompt
again; not while a full-screen program runs.

For interactive `pi`, `claude`, `codex`, `opencode` and `gemini` commands, the terminal restores
the pre-agent screen and scrollback when the shell returns. It uses shell prompt markers or,
without those, recognizes common prompts and bracketed-paste and cursor changes. Wrappers and
custom prompts without markers may not be recognized. Plain output such as `claude -p` stays.
If you reattach a robotou pane while a recognized agent is running, an updated server also sends
the earlier screen and up to 2,000 rows (1 MiB of text) of earlier scrollback. The temporary
agent screen is discarded on return to the shell, not the agent's own session records.

Click **×** on a terminal tab or right-click the tab and choose **Close terminal session**.
Closing a background tab leaves the current shell selected. Closing a tab ends its shell just like Alt+W.
A terminal tab also closes when its shell ends (`exit`, Ctrl+D). Closing the last one
hides the terminal panel; showing it again starts a fresh shell.

**Detach and resume.** On Linux, macOS and Windows the first kept terminal starts a
shared `server terminal-keeper` process in the server's private directory. It owns the shells,
screen buffers and instance IDs. An empty host exits after its last link closes.
The manager normally exits after a minute of inactivity.
`robotou server list`, `kill <name>`, `restart`, `stop` and `status` work
from any terminal; `robotou server uninstall` stops it and removes its files. After an
upgrade a second server can run beside one that still keeps shells; `status` names it, and `stop` and
`uninstall` stop both. Where no server can run apart from robotou (its data folder cannot be
written, say), robotou says so: everything works, but shells and jobs end with it. A server left by an
older robotou (before M8) is replaced when it keeps no shells; while it keeps some, new shells say
so, and `robotou server stop` ends them (`status` counts them). Shells that a much older robotou
kept in tmux are left running there but not shown any more; while there are some, robotou says so at
start. See them with `tmux -L robotou attach`, or end them all with `tmux -L robotou kill-server`.

**Shared terminal labels.** Open **Session manager** with **Alt+2**, select a running local or
host terminal and press **F2**, or right-click it and choose **Rename shared terminal…**.
Only the highlighted terminal changes, even when several rows are marked. Edit the label
and press **Ctrl+S** or **Enter** to save. **Ctrl+U** clears the field. Save the empty
field to restore the default, or press **Esc** to cancel. The limit is 64 UTF-16 units
on one line. If another client has changed the name, reopen the editor to see the new value.

With the session manager open, robotou subscribes to changes for up to 16 terminals per
server. The regular three-second refresh covers the remaining rows. **F5** refreshes
immediately. Older servers still list sessions but need an update to support shared names.
The local sub-tab title set by `term rename` remains independent.

From the command line, copy a running terminal's name from the fourth column of
`robotou server list`. For example, to label terminal `dev`, run
`printf '%s\n' 'Build output' | robotou server label dev`. Send an empty line to reset it.
The session manager displays and filters the label alongside the original name. The original
name still selects the terminal for attach, interrupt and kill. Everyone using the same
server can read and change labels. Keep secrets out of them.

The server stores labels under `workspace-labels-v1` in its private server directory.
The key combines the declared workspace root (or original launch directory) and exact attach name. Changing directories
inside the shell does not change the key. Starting that terminal again in the same workspace
restores its label after a normal exit or server restart. Sending an empty line or explicitly
running `robotou server kill dev` removes the saved label. Older servers may keep it in memory
only. A failed save leaves the displayed name unchanged.

`robotou server labels` prints `robotou:labels-v1` followed by tab-separated name and label
pairs for labeled terminals. `robotou server watch-label dev` prints the initial value and
subsequent changes as lines beginning with `display` and a tab. Ignore empty heartbeat lines.
Legacy five-column output stays unchanged. Protocol clients check `session-labels-v1` in
the welcome capabilities before using the new control requests.

**Find running terminals from another device.** Run `robotou server workspaces` on the
host to get JSON for the current account. It includes only workspaces with live terminals.
Terminals without a declared workspace appear under `unassigned`, including all terminals
when the daemon only supports the older five-column `robotou server list`.

Desktop workspace terminals declare their root automatically. To do this from a shell,
use `robotou server attach dev --workspace /work/app --cwd /work/app/src`. The root
must be an existing absolute directory on the host. The server records it at creation.
Running `cd`, changing a label or attaching again leaves the association intact.

For a fresh client, [the stdio recovery protocol](architecture/terminal-recovery.md)
can check a terminal instance and return up to 2,000 rendered history rows (256 KiB).
Ordinary `server attach` still starts with the current screen.

With the shells kept:

- `detach` (Ctrl+Alt+D) quits and leaves the shells running, here and on a host; what runs in
  them goes on;
- `robotou` again resumes: the last workspace opens with its shells reattached, and a remote
  workspace that was open opens again, connects and reattaches its terminals on the host;
- `quit` (Alt+Q) asks first. **Keep running** (`k`) is like `detach`. **Close terminals**
  (`y` or Alt+Q again) ends them here and on the host. Enter defaults to **Cancel**.
  Temporary terminals cannot be kept; the prompt warns before closing them. Closing a
  sub-tab (Alt+W) ends its shell;
- switching to another workspace keeps the one you leave running, for when you come back;
- a second robotou in the same folder gets shells of its own: a shell another robotou shows is
  never reattached under it.

### Telnet and serial sessions

Run `sessions devices`, or press **t** in the session manager (**Alt+2**). Choose
**New Telnet session** or **New serial session**.
Each connection runs in a terminal sub-tab on the client, including in an SSH
workspace. No external shell, Telnet executable or serial console program is needed.

| Connection | Settings |
| --- | --- |
| Telnet | Enter a hostname or IP and a port (default 23). `telnet router.local 23` pre-fills the form. |
| Serial | Type a device or use **Ctrl+Space** to list local ports. **F5** refreshes the list. **Tab** accepts a choice. |
| Serial framing | `serial COM3 115200` or `serial /dev/ttyUSB0 115200` opens the form. Defaults are 115200 baud, 8 data bits, no parity, 1 stop bit and no flow control. |

Telnet sends data in clear text. Use it only on a trusted network. Use SSH for
encrypted connections. Never put credentials in a profile. Enter them only at
a terminal prompt. The profile file is plain JSON in the user configuration
directory (`terminal-connections.json`).

Use **Tab** and **Shift+Tab** to move between fields. Use **←/→** or click
to change data bits (5–8), parity (none/odd/even), stop bits (1/2) and flow
control (none, XON/XOFF or RTS/CTS). **Ctrl+S** saves without connecting.
Choose **Save and connect** to open the terminal. **Esc** backs out.

Open device terminals also appear under **Attached** in Sessions. Press
**Enter** to show the tab, **R** to reconnect a disconnected device, or **x**
then **y** to close it. Closing a tab preserves the connection profile.

In the list, **Enter** opens or focuses a saved connection. Click the row or
press **→** for its actions. **x** asks before closing its tab. **Alt+W** also
closes the active terminal. Close it before editing (**F2**) or deleting
(**Delete**) the profile. **F5** reloads profiles. After a disconnect, reopen
the profile to reconnect. Device connections stay out of shell history and
are never reopened automatically on workspace restore.

### Terminal sessions

**Create on the host.** In an SSH workspace, run `sessions new-host`. The same action is at the
top of **Add from host** in Session manager when the filter is empty.
Use the configured **New terminal** shortcut (default **Alt+Shift+T**) in that picker to open the form.
Enter an optional display name, then press **Enter** or **Ctrl+S**. **Esc** cancels.
The host starts its default shell in the current project directory and the client connects to that instance.
Closing the tab detaches it. Other clients can use **Add from host** to reconnect.
Sessions with the same display name are independent. If a connection breaks during creation,
check the host list before trying again. The host must support instance-checked resume.

In an SSH workspace, press **h** in Session manager or run `sessions host`.
The host lists running shells from all its
workspaces and any unassigned shells. Type to filter, press **Ctrl+U** to clear or **F5** to refresh.
Press **Enter** or double-click to open a shell. **Esc** closes the picker.

The host checks the instance before reconnecting. If a shell was replaced, refresh and select it again.
Older servers may need an update. If another client is attached, confirm shared input first.
Robotou switches to a matching open workspace on the same SSH host and root when available.
Unassigned shells open in the current workspace. The shell’s working directory does not determine its owner.
Closing it leaves the shell running. The list, imported tab and any history returned by the host
stay in memory only. SSH profiles, layouts and unsaved drafts keep their existing storage settings.

With Terminal focused, use **View → Split right** (Ctrl+Alt+\) or **Split down** (Ctrl+Alt+−).
Alt+A also accepts `vsplit` or `split`. These commands follow the current keymap.
Split again to nest layouts. Click a shell or its tab to focus it. Drag a divider to resize.
In a very small panel only the active shell is shown. Expand it to see the group again.
Closing a shell gives its remaining space to its neighbor. Split positions last for this run.

Click **Session manager**, press **Alt+2** or run `sessions` to open the dialog.
The numbered strip shows open workspaces. Click a name or use ←/→ or 1–9 to preview a different workspace.
Press Enter or click the switch button to activate it. Esc closes the preview without switching.
The preview is read-only. F5 refreshes it. The active workspace retains its own filters and marks.
The **Open local folder** button stays at the top (shortened to **Open** when narrow); click it or press
**l** in the main window. Press **n** for a new terminal, **t** for Telnet / Serial, **h** to add a
session from the current host, or **o** to include jobs from all workspaces, including the current
one. These actions are suppressed while another workspace is being previewed. Enter shows the
selected row when the active workspace is listed. An empty manager offers clickable **Open local
folder** and **New terminal** actions. A filter with no results says **No matches. Esc clears the filter.**
The local-folder action is hidden in a secondary window. Cancelling its prompt returns to the same
Session manager without switching or closing the current session.

**Safe restart.** The active workspace row shows the running daemon and its connections.
SSH also shows the installed build from login. Older daemons report terminal attachments only.
An update on disk leaves existing terminals running. After an in-place update, reconnect to see the new build number.

Press **u** or choose **Safe restart** in the manager. Review the server-wide counts and confirm, or press **Esc** to cancel.
`robotou server restart` queues the same operation. The manager waits for saved shared drafts,
finished kept processes and closed management connections. Direct terminal links can stay open.
The next connection starts the installed manager and rediscovers the same terminal host.

Local terminals use a direct authenticated link. SSH uses a `server stdio` relay for each
connection. A scheduled restart waits for these relays. After unexpected manager loss,
reconnect and resume the listed instance. Screen history is bounded and input is never retried.
A disconnected terminal can continue running while its manager is down.

**Limits.** `server stop` and `server uninstall` end the terminals. Losing the shared
terminal host or rebooting loses all its shells. Update the host itself after its last session ends.
A compatible 0.10.4 daemon retains its own terminals while new ones run on the shared host.
Legacy terminals without instance IDs support attachment by name only. A daemon without
safe restart must be left running until all work ends and it has been idle for 60 seconds.

**Session manager** lists the workspace's terminal
sessions kept here and, in a remote workspace, kept by robotou's server on its host. Each row shows whether a
terminal shows it (green `here`; yellow `elsewhere`, another robotou or terminal; grey
`detached`), how long it has been idle, the program in front, its name and its folder. It lists
them again every 3 seconds while open (F5 at once). Space marks or unmarks a session or job and
moves down; Shift+↑/↓ extends, Ctrl+A marks all shown sessions and jobs, and Esc clears. Mouse
marking is the same as in files. Marks have `✓`, are counted in the title, follow session and job
IDs through refreshes, and disappear when a row does. Enter shows the session in the terminal
panel; `x` asks once to end all marked sessions and running jobs, naming the count, or asks about
the selected row when nothing is marked. Only `y` ends them (closing their sub-tabs here too).
All terminal input is sent before the kills; successful rows disappear and failures stay marked,
with one counted result. `i` types Ctrl+C into a session (shown or not). `d` detaches the other
terminals showing it (another robotou, or a terminal attached by hand): it keeps running. A
robotou that was showing a host session says `another robotou took this terminal` instead of
reconnecting (its session manager shows it again); one showing a local kept shell closes that
sub-tab. On a host with robotou's server, a session shown here
stays shown; elsewhere one shown here is refused, as it would be detached here too. On the host
it also lists sessions left under the names robotou used before each folder had its own
(`robotou-<profile>`, `robotou-<profile>-2`), marked `old name`, so they can be ended.

The manager also lists the workspace's **kept jobs**, on this machine or on the host (the agent's and
plugins' commands, and any started with the server's `job_start`), newest first: a mark (green: running;
red ✗: failed; grey ✓: exited 0), how it stands (`running`, `exited 0`, `failed 2`, or what ended
it, such as `ended: host restarted`), how long it ran, when it started, how much it wrote, its
name, command and folder; while it runs, also its share of a processor since the last listing
(`150%` is one and a half processors busy) and the memory it and what it started use (on Linux
and Windows). On a job:

- Enter reads its whole output into an editor tab (a file under robotou's remote cache, with a
  first line saying how the job stands; a note says where output was cut past 16 MiB), to search,
  copy or save;
- `x` asks `End this job?`; `y` asks it to end (SIGTERM, Ctrl+Break on Windows) and makes it end
  5 seconds later, with whatever it started;
- `i` interrupts it (SIGINT / Ctrl+C), `a` runs the same command again in the same folder with the
  same environment, Ctrl+C copies its command, F2 renames it (`sessions rename <job> <name>` is
  put on the command line; the command stays);
- `f` forgets a finished job (its output goes); `F` forgets every finished job of the workspace.

`s` sorts the jobs: newest first, by name, running first, by CPU, by memory, by output, longest
first. Ctrl+F filters every group: the rows holding what is typed (any case) are shown; Enter keeps
the filter and gives the keys back, Esc clears it.

`o` lists the jobs of the host's other workspaces too, marked `another workspace`, so nothing is
left running unseen (`F` still forgets only this workspace's). A job of the workspace seen running
that ends while the manager is closed appears on the status line. The launcher counts unseen
completions (`Session manager •2`) until you reopen it. While known jobs are running, Robotou checks
every three seconds just after closing the dialog and every ten seconds thereafter. Under the jobs, **Attached while connected** lists what
runs for the workspace (here or on a host) only while robotou is connected: language servers, the debugger and port
forwards, with how each stands; `c` copies one, `R` restarts a language server, and each is
stopped with its own command (`lsp`, `debug`, `ports`).

A kept shell scrolls back in the pane as any other; after a reattach the scrollback starts at the
screen it shows again. `[terminal]
keep_running = false` in `config.toml` turns keeping off: shells then end with robotou, as do
debug sessions and language servers.

## Configuration files

Configuration is read at startup from the directory resolved by `directories::ProjectDirs` for
`robotou`. Typical locations:

- Linux: `$XDG_CONFIG_HOME/robotou`, or `~/.config/robotou`.
- Windows: `%APPDATA%\robotou\config`.

Set `ROBOTOU_HOME` to a folder to keep everything elsewhere: configuration in `$ROBOTOU_HOME/config`,
and sessions, logs and other data in `$ROBOTOU_HOME/data`. The tests use this to stay out of your
real folders.

`config.toml` holds LSP, Agent/provider, browser and file-preview settings; `keymap.toml` holds key overrides.
Keep API keys in environment variables, not in configuration or sessions.

The **settings** box (**⚙ Settings** in the top row, or File → Settings) is a form of every
setting, grouped by section (appearance and language, keys, agent, files, terminal, updates, web, vault, language servers, remote hosts). Each row
shows the value set in `config.toml`, or the default (marked `default`), and what the setting
does. A change is saved to `config.toml` at once, after the same checks as a save of the file;
comments and everything else in the file stay as they were. Settings take effect when robotou is
restarted.

| In the form | Key / mouse |
| --- | --- |
| Choose a setting | Tab / Shift+Tab or ↓ / ↑, PgUp/PgDn, wheel or click a row |
| Switch on/off | Space or click the checkbox |
| Open a ▾ list | Space or click the value; arrows preview, Space/Enter or Ctrl+S accepts, Esc cancels |
| Type a number, text or command | Enter, type, Ctrl+S saves; Esc backs out one layer |
| Back to the default (removes it from the file) | Del |
| Add a remote host | `Add a host…`, then `id destination root` |
| Edit the file as text / `keymap.toml` / set up a provider | `c` / `k` / `p`, or the buttons at the end |

Moving away from an edited setting with Tab or an arrow validates and applies it
just like clicking another row. Press Esc to cancel the edit first.
Space stays literal in text fields. In a radio group use ←/→ to move the
selection, or click an option. Space selects without unchecking the active
option. In a browser form, accepting a dropdown does not submit the page.
In the provider wizard, Space selects a row. Ctrl+S saves at the review
step only. Esc closes the innermost list, edit or dialog first.

Settings found in the palette (`keep running`, `language`) open the form at their row.

| Action | Command / key |
| --- | --- |
| The settings form | `settings` |
| Edit/create `config.toml` as text | `settings config`, or `c` in the form |
| Edit/create `keymap.toml` | `settings keymap`, or `k` in the form |
| Validate and save | Ctrl+S / `settings save` |
| Reload the on-disk version | `settings reload` |
| Close the draft | `settings close` |
| Switch between the two files | Alt+Left / Alt+Right |
| Help / return to editor | F1 / `settings help` |
| Scroll help or validation errors | PgUp / PgDn |

Edits remain drafts until an explicit save. Leaving, switching files, closing or quitting with a dirty
draft prompts for **s** (save), **d** (discard) or Esc (cancel). For workspace navigation/quit, repeat
the original action after resolving the prompt. Validation failures retain both the draft and the
previous file; Esc returns from the error details to editing. Find/replace, undo/redo and clipboard
use the existing editor. TOML comments start with `#`; the generic Ctrl+/ `//` shortcut is disabled.

Saving validates the same LSP, Agent/provider, browser and keymap rules used by startup. Invalid
Agent/browser value types are now rejected rather than silently defaulted. Provider endpoints and
browser search URLs must be HTTP(S); browser home also accepts `about:`. Comments and unrelated
configuration sections are saved exactly as edited, without reserializing the document.

External creation, modification or deletion since opening is a conflict, not permission to overwrite.
Use reload and explicitly discard the stale draft to review the current file before reapplying edits.
Saves use a synced temporary file in the same directory and atomic replacement (new files are created
without overwriting an existing path). Conflict detection is optimistic: it does not serialize a
non-cooperating external writer that races the final comparison/rename. Read-only and symlink files
are refused; the editor accepts UTF-8 files up to 1 MiB.

Use **Export settings** in the Settings header or run `settings export`.
The ZIP appears under `exports/` in the configuration directory. It contains the saved
config and keymap, SQL and terminal connections, the Outlook application ID,
and plugin manifests. Unsaved drafts, key files, vaults, plugin programs and session
data are excluded. The ZIP is unencrypted. Inline values and paths remain intact.
Inspect the files before transfer. On the new client, close robotou, copy the contents
of `config/` into its configuration directory, check machine-specific paths and restart.
Reinstall plugins and supply credentials locally.

A successful save shows **RESTART REQUIRED**. No live component is reconfigured. Settings drafts are
not persisted in sessions; environment secret values are never fetched by the settings editor.

Example `config.toml` using a local Ollama instance (install/pull the chosen model separately):

```toml
[agent]
provider = "ollama"
max_tool_rounds = 25
show_pages = true

[providers.ollama]
model = "llama3.1"
base_url = "http://localhost:11434/v1"

[browser]
search_url = "https://www.bing.com/search?q={}"  # the default

[update]
check = true          # look for a newer build once a day at start (release builds only)
auto = false          # install and restart after a successful update
server = "ask"        # a host's older robotou server: "ask" to upgrade it, "always" (when it
                      # runs no terminals) or "never"

[files]
icons = true          # icons before names in the files tree; false if your font shows boxes
watch = true          # the tree follows changes on disk and on the host; false for huge trees

[lsp.rust]
command = ["rust-analyzer"]

[lsp.python]
enabled = false
```

### Language

robotou's own text can be shown in English or Simplified Chinese (简体中文):

```toml
[ui]
language = "auto"   # auto (default): the system's; or "en", "zh-CN"
hints = "smart"     # the key hints row: smart (default, learns), always or off
tooltips = true     # tooltips when the pointer rests on a button, tab or status item
scrollbars = "auto" # vertical bars when content does not fit; "off" hides them
```

`auto` takes the language from `LC_ALL`, `LC_MESSAGES` or `LANG` (the first that is set), else
from the system's own setting (Windows). Unsupported system languages and older configurations
that specify `ja`, `jp` or `ja-JP` use English. This does not rewrite your configuration.
Changes take effect after you restart robotou.

The following are translated:
- the status bar's items and the name of what is open
- the key hints
- the palette: its titles, headings and command titles
- the menus
- the welcome page
- the Settings page and the provider wizard
- messages in the status bar, errors, and the command line's own output (`robotou update`, say)
- the SQL, Sessions, 2FA codes, Mail, Problems, Usages and Debug panes
- the files, git, terminal and editor panes: their messages, the find bar and the notes the
  terminal writes when a connection drops
- the agent, web, remote host, language server and debugger messages, and the `about:` pages

Never translated: what you type (commands, SQL), file names, what programs, language servers
and debuggers print (git's errors, SQLite's), web pages, and what the agent's tools tell the
model. One exception: when a tool fails because git or the host connection failed, the model
may see that error in your language.
What you type stays the same in every language: command words (`sql connect`, `split`), tab
names and file names are never translated.

## Remote hosts (in progress)

Remote workspaces are being built (M7). You can connect to a host, browse a project on it, and
edit and save its files, use a terminal on it that survives a lost connection, use git on it, run builds and tests on it, and let the agent work on it. Hosts are configured in
`config.toml`; how to reach them (address, port, user, keys, jump hosts) stays in `~/.ssh/config`,
which `ssh` reads itself:

```toml
[[remote.hosts]]
id = "dev"                   # letters, digits, -, _ or .
destination = "deb@dev"      # an SSH config alias or user@host
root = "/home/deb/project"   # absolute path on the host
name = "Debian dev box"      # optional
forwards = ["8080"]          # optional: ports forwarded while it is open
# usb = ["0483:374b"]        # optional approval for a future USB mapping attempt
```

USB mapping is hidden by default. Enable it in **Settings → Advanced features** or
set `usb_mapping = true` under `[advanced]` and restart. Disabling it stops sharing and
hides the host USB selectors. Saved device IDs and local serial terminals are unaffected.
On Linux, choose **File → USB mapping** or run `usb` (also `remote usb list`).
Type to filter devices, press **Enter** for drivers and matching saved hosts, and
use **F5** to refresh after plugging in a device or changing a profile. **Esc**
returns to the list, clears a filter, then closes the window.

If a Linux SSH workspace is connected, opening the list or pressing **F5**
checks the remote server for `usbip`, `sudo` and `modprobe`. See the result in
device details. This uses the current login and runs an unprivileged check.
After a disconnect, press **F5** on the new connection. If the server is
too old for the check, update it with `remote server install`.

Under **Settings → Remote hosts**, select the host’s **usb** field. Press
**Ctrl+Space** to list local models, **Tab** to insert a suggestion and **Enter**
to save. You can also type space-separated `VID:PID` pairs. Clear the field to
remove the selectors. A selector covers all devices of that model, including
identical units. Saving selectors does not start sharing.

In a Linux SSH workspace, select a local USB device and click its serial rate or
mounted volume. Check the destination and select **Start sharing**. The default is
**Cancel**. The arrow keys and Enter work too. Reopen `usb` and choose **Stop sharing**
to disconnect. One share stays active until stopped, disconnected or the workspace changes.
Use a trusted host running a matching robotou server. The transport uses the current SSH link.

- USB serial ports (`ttyUSB*`, `ttyACM*`) appear on the host as a bidirectional
  `/dev/pts/N`. Use the baud rate selected locally, 8N1 without flow control.
- Mount a USB drive locally under `/media`, `/run/media` or `/mnt`. A Linux host with
  FUSE can read it at `~/Robotou-USB`. The directory must be empty. The file list
  captures up to 8,192 entries, 64 levels and 1 MiB of metadata. Reconnect to refresh it.
  Hidden files, symlinks, special files and nested mounts are excluded.

These shares need no USB/IP driver changes. They expose serial bytes or read-only files.

The host picker also offers the `Host` names of `~/.ssh/config` and of the files it includes, without
patterns like `*`. As for `ssh`, an `Include` below a `Host` line counts only for that line's hosts: put
it at the top of the file.

robotou runs the system `ssh`, and host key checking is never turned off. On the first connection to
a host that is not in `known_hosts`, robotou shows its key's fingerprint; type `yes` to trust it, and
`ssh` adds it. A host whose key **changed** is refused: find out why, and if it is right, remove the
old key with `ssh-keygen -R <host>` and connect again. Keys and the agent are tried first. When the host does not take them but takes a
password, robotou asks for it and connects again; a wrong one is asked for again, not resent. The
password is kept in memory only, for reconnecting, until `ssh disconnect` or quitting. This needs
OpenSSH 8.4 or newer here.

A key with a passphrase that is not in the agent is asked about the same way, and the passphrase is
kept like a password; Enter on nothing goes on without that key. A host that wants a **one-time code**
is answered while it waits, for about two minutes. A code is never kept. Connecting to a host that
has robotou's server takes one login, so one code: the same `ssh` looks at the host and then
carries the server's traffic. A Windows host, a terminal on the host, a forwarded port and
installing the server are logins of their own; when the host takes each code only once, wait for
the next. On Linux and macOS, `ControlMaster auto` with `ControlPath` and `ControlPersist` in
`~/.ssh/config` makes one login do for those too. When a connection drops, connect again with
`ssh connect`: work in the background never asks for a code.

### Workspace IPv6

Open a remote workspace as usual. Even if the SSH alias points at an IPv4 address,
the first login can learn a stable public IPv6 address from the remote host.
On Linux and other POSIX hosts this uses the existing login, `ip` or `ifconfig`, and `awk`.
The workspace keeps its original name, account, port, and host key identity.
The connection status shows the address family reported by the SSH server.

On the next connection, robotou tries the remembered address with a connection
timeout of at most three seconds. If the network is unreachable or refuses the
connection, robotou retries the original SSH destination, including IPv4 when available.
It keeps the normal reconnect schedule if both fail. A changed or unknown host key,
authentication failure or cancellation stops address switching. The client never
replays a workspace command to switch addresses.

The client uses the local OpenSSH configuration to check whether a direct connection
is appropriate. Jump hosts, proxies, explicit address families, bound addresses or
interfaces, and canonicalized host names keep their configured route. If the host
reports no eligible address or local SSH configuration lookup fails, the original entry still works.

The cache lives on the client under `<data dir>/ssh-ipv6-v1`. Entries expire after
seven days without a refresh. An unreachable address is skipped for ten minutes.
A new address learned during fallback is eligible on the next connection.
Close the client and remove this cache to forget all learned addresses.

### Automatic SSH routing on Linux

Open **Sessions → Connection center** or click the workspace in the status bar and choose
**Connection center**. New installations use automatic routing. An established SSH session
stays connected until you confirm a reconnect or the connection drops.

**Advanced network settings** lists the SSH host's IPv4 and IPv6 addresses by interface.
The dot marks the server side of the current connection. Updated Unix workspace servers
send the list on the first workspace metrics request. Once a minute the client sends a change
token with an ordinary status request. The server includes the list only when it has changed.
Fast counters such as CPU utilization and I/O rates still share one sample every two seconds
by default. Changing the workspace or reconnecting clears the previous address cache.
With older servers or telemetry disabled,
eligible POSIX logins use the address list collected at sign-in. At most 256 entries are shown.

For direct connections the client checks every five minutes. It compares the current address
with up to four alternatives on the configured SSH port. Each measurement opens and closes
a TCP connection without sending login data. These connections may appear in server logs.
The configured SSH hostname must resolve to both addresses. The current address can also
be a learned IPv6 address already authenticated by SSH with strict host key checking.
The alternate must also appear in the host inventory. Loopback, link-local and multicast
addresses are excluded. A single literal IP without a previously authenticated alternative has no route to compare.

The client suggests a reconnect when the same address saves at least 20 ms and 30% on TCP
setup in three consecutive checks. Repeated notices for that address are muted for a day
within the session. Open **Connection center → Reconnect** to review the suggestion.
New logins and reconnects can use a recent winning address with strict host key checking
against the original SSH identity. A connection failure before authentication can fall back to
the original destination. Measured preferences expire after 11 minutes without a refresh.

Automatic comparisons follow system routing, including VPN policies. Explicit routes, jumps,
SSH proxies, fixed address families and explicit bindings disable direct comparison.
Use `ssh route system` to turn off background comparisons and `ssh route auto` to restore them.

#### Advanced interface settings

Choose **Advanced network settings**, then **Workspace route** or **Global route**.
Click a device or press Space to toggle it. Press Ctrl+S to save or Esc to cancel.
Workspace settings take precedence over the client default. Offline selections stay visible.

| Checked interfaces | What happens on the next connection |
| --- | --- |
| None | Inherit the global setting, or reset the global setting to automatic. |
| One | Use only that interface. If it goes offline, the connection fails. |
| Two or more | Rank the checked interfaces and retry only within that set. |

Smart selection compares recent TCP connection times and failures for each destination
with the number of active workspace server connections on each interface. The history
expires after ten minutes. It does not combine bandwidth or move a live SSH session.
Hover over the workspace or run `ssh status` to check the selected interface and IPv6 fallback.

When an interface is selected, both the remembered IPv6 attempt and the original
destination use Linux device-bound TCP sockets. OpenSSH accepts the connected socket via
`ProxyUseFdpass`. Connection sharing is disabled for those attempts. A conflicting jump host,
proxy or explicit bind setting stops the connection. Clear the selection to use such a profile.
The setting applies to robotou workspace SSH connections. DNS uses the system resolver,
and this leaves system routes and commands typed into a shell unchanged.

### Connection center on Linux

Open **Sessions → Connection center** or run `session connections`. The dot marks the active
workspace. The highlighted row is the one you are inspecting. An asterisk marks unsaved edits.
Selecting another row leaves the current editor, terminal and drafts in place.

| Action | Shortcut |
| --- | --- |
| Move between running workspaces | ↑ / ↓, Home / End or click a row |
| Switch to the selected workspace | Enter |
| View host addresses and advanced network settings | A |
| Edit the selected SSH workspace or global default in advanced settings | E or G |
| Toggle a device, then apply or discard | Space or Enter, then Ctrl+S or Esc |
| Request a new login for the selected SSH session | R, then confirm |
| Refresh the settings or close | F5 or Esc |

The main table shows the active interface, address family and recent round-trip time (RTT)
reported by workspace telemetry. A dash means no measurement is available.
The interface picker shows active bound connections on this machine. TCP setup times and
failures are recent observations for the selected connection's endpoint, including its port.
They can differ from live application RTT. Opening the list does not trigger a comparison.

Overrides are local to a profile ID or SSH destination and its remote folder.
For a connected workspace under the remote home folder, reopening by absolute path or
`~/` path uses the same selection. Opening a different SSH alias can select a different policy.
Settings under `<data dir>/ssh-routes-v1` are separate from the workspace's saved documents.

**Reconnect** brings the selected session forward and asks before replacing its SSH link.
Check the host, folder and intended route before confirming. Terminals, forwarded ports and
running jobs can be interrupted. Cancel to keep the current connection.
An active transfer or workspace operation may need to finish first.

### Continue an SSH editor layout on another device

1. Open a regular SSH workspace and a synced text file. Pause for a few seconds to let the layout save.
   To save immediately or override a previous layout, choose **File → Save editor layout on host**.
   Review the relative file names. Confirm to replace this account's previous layout for the project, or press Esc to cancel.
2. On the second device, open the same project with the same SSH account.
   Choose **File → Restore editor layout from host**. Both actions are also in the actions palette.

The host stores layouts per canonical project directory in its private Robotou server directory.
It includes remote text tabs, their order, cursor and scroll positions,
the active editor and split directions and proportions. A layout is limited to 32 files, eight split levels and 64 KiB.
It survives a server restart. The host must support `workspace-layout-v1`. Update it with `remote server install` if needed.

Restoring reads the current versions of these files. Missing, already open and unsent files are skipped.
If your editor already has files, the restored panes open beside them. Cursor positions adapt to shorter files.
Save your edits separately. The layout excludes text, local paths, previews, terminals, credentials and unsaved drafts.
The active workspace checks the host on open. It samples locally every two seconds and sends only
a changed nonempty layout after two matching samples. Another device's different layout pauses automatic writes.
Use the File menu to restore the saved layout or explicitly replace it. Set `ROBOTOU_NO_AUTO_LAYOUT=1`
before launching to disable automatic reads and writes. Manual commands remain available.

**File → Editor layout history** (`remote layout-history`) lists the latest eight distinct layouts,
including the current one. Each row shows local time, file count and the first file with its line.
Use ↑/↓ and Enter or click a row. Esc leaves the current view untouched. On a conflict, choose
**Keep current layout** to pause sharing, or pick a version to restore locally.
Use **Save editor layout on host** to confirm publication and resume automatic sharing.

Restoring history reuses clean tabs when the file set matches, preserving their undo history.
With a different set of files, it keeps existing panes and adds the missing files alongside them.
Dirty buffers and active selections keep their positions. Historical layouts contain no file contents.
Hosts without `workspace-layout-history-v1` still support their existing save and restore actions.

### Remote workspace commands

| Action | Command |
| --- | --- |
| Open a folder on a host as the workspace (pick or type a host, then the folder) | `remote open` |
| Open a profile's root, or a host's home directory | `remote open <profile id, alias or user@host>` |
| Open another folder there | `remote open <host> <folder>` (`~/p`, `p` or `/srv/p`) |
| Back to the local project (the connection stays) | `remote close` |
| A terminal on the host, in the workspace's root | `remote terminal` |
| Run a build or test on the host | `term run <command>` (in a remote workspace) |
| Choose a recent layout or keep the current one | `remote layout-history` |
| Save editor tabs and splits on the host | `remote layout-save` |
| Restore editor tabs and splits from the host | `remote layout-restore` |
| Send files whose save did not reach the host | `remote push` |
| After a conflict: replace the host's file with yours | `remote overwrite` |
| After a conflict: take the host's file instead of yours | `remote revert` |
| Compare your copy with the host's file | `remote diff` |
| Pick a port the host listens on and forward it here (Enter again stops it) | `ports` (Ctrl+Alt+P, or File → Ports) |
| See and end the workspace's terminal sessions, here and on the host | `sessions` (or Sessions → Session manager) |
| Forward a local port to the host | `remote forward 8080`, `8080:3000` or `15432:db:5432` |
| Stop forwarding / list forwards | `remote unforward <port>` / `remote forwards` |
| Connect only (pick a host) | `ssh connect` |
| Connect to a host directly | `ssh connect <alias or user@host>` |
| Disconnect, and forget the host's password and passphrases | `ssh disconnect` |
| Show the connection and route | `ssh status` |
| Inspect running workspaces on Linux | `session connections` |
| Confirm a new SSH login for this session on Linux | `ssh reconnect` |
| Open the advanced global interface settings on Linux | `ssh route` |
| Restore automatic routing | `ssh route auto` |
| Restrict new connections to one interface | `ssh route use wlp4s0` |
| Balance new connections across a set | `ssh route use wlp4s0 tun0` |
| Restore system routing | `ssh route system` |

While connected, the status line shows the host and what it has, e.g.
`SSH dev: connected · Linux x86_64 · robotou server · git`. While `remote open` reads the
folder, it says `opening host:/folder…`; the local project, or a workspace on the same host, stays
usable and is replaced only after that read succeeds. A workspace on another host is closed before
robotou connects. A host without robotou's server
shows `no robotou server: remote server install`, and one whose server is too old for this
robotou says so; a workspace does not open on either until it has the right server. `remote open`
asks whether to put it there, and opens the folder after; or type `remote server install` in the
command line (Alt+A) and agree in the confirm box. An unreachable host, or one whose
connection is lost, is tried again quickly 3 times (about 1 s, 2 s, 4 s), then about once a
minute, with a little jitter, until it comes back. The status line says that it is still trying,
when the next try is, and that `ssh connect <host>` tries now. The once-a-minute tries never ask
for a password, code or host-key decision: remembered passwords and key passphrases, key files and
the agent may still work. A try that needs the user, a refused login, or an unknown or changed
host key stops with `action needed` and is not repeated. Closing or switching the remote
workspace, `detach`, `quit`, or an explicit disconnect stops its automatic tries.

In a remote workspace the files tree and the palette list the project on the host, with the same
rules as locally (`.gitignore` applies, `.git` is hidden), loading folders as you expand them.
The files go through the host's robotou server (see `remote server install`), over the
connection's `ssh <host> -- robotou server stdio`: the host applies the rules itself (its global
git excludes too), checks a save and replaces the file in one place, and the agent's
`search_text` runs the local search there. Opening a file copies it into a local cache, `<data>/remote/<profile>/<root>/…`, and the
editor works on that copy. Saving writes the copy, then sends it to the host: the new text goes to a
temporary file next to the original, which is then renamed over it, so the host's file is never
half written, and it keeps its permissions. The status line says `saved to the host: <file>`.

- If the host's file **changed since you opened it** (its size, time or contents differ), nothing
  is overwritten: you get `NOT saved to the host … changed on the host`, and both versions are
  kept. `remote overwrite` replaces the host's file with yours; `remote revert` takes the
  host's file into the editor (refused while you have unsaved changes).
- If the save **cannot be done** (the host is unreachable, the folder is read-only, …) your text
  stays in the local copy, marked unsent; `remote push` sends it when it can.
- Unsent and conflicting files are counted on the status line (`1 not on host`) and kept in a
  journal next to the cache, so closing the workspace or quitting loses nothing. A kept copy is
  never fetched over; reopening the file shows your version.
- **Offline:** when the host cannot be reached, a file you opened before opens from the cache
  (the status line says `offline: …`), and saving keeps your text here. A file operation that
  fails because the connection is gone makes the connection check itself; once the host is back,
  queued saves are sent by themselves (still checked for conflicts), as they are when the
  workspace opens. `remote push` sends them by hand.
- `remote diff` shows the host's current text against yours in a read-only tab, without
  changing either, to decide a conflict before `remote overwrite` or `remote revert`.
- Not handled yet: saving through a symbolic link on the host is refused, and a replaced file
  gets your user as owner. The last check and the rename are separate steps, so a change on
  the host in the moment between them can still be overwritten.
- Copies of remote files are not reopened from a session.
- **Language servers run on the host:** for a remote workspace robotou's server there starts
  the configured server (e.g. `rust-analyzer`) in the root. A server on the host's login PATH is
  preferred. When the user accepts an installation, it is installed in robotou's data folder on
  that host for the host's OS and CPU; if the host cannot download a pinned release, robotou
  downloads it here and copies it there. File paths in its messages are mapped between the cache
  and the host, so diagnostics, hover, completion and going to a definition work; a definition in a
  file not opened yet is fetched first. After an outage the servers are started again. A rename
  that would change files not fetched yet is not applied (open them first).

**Ports** (`ports`, Ctrl+Alt+P, or File → Ports) lists the TCP ports the host listens on (from
`ss`, `netstat` or `lsof`, with the program when the host says), the forwards running first
(⇄). Enter on a port asks which port on this machine to use: it suggests the same one, or the next
free ones when something here holds it; pick one with ↑↓ or type another, and Enter forwards. A port
in use is said so, and you choose again. Enter on a forward stops it; the popup stays open. Typing in
the list filters, or types a rule such as `8080:3000` (port 8080 here to the host's 3000).

**Port forwards** listen on `127.0.0.1` only, never on the network: `remote forward 8080` makes
`http://127.0.0.1:8080` reach port 8080 on the host (`8080:3000` reaches its port 3000,
`15432:db:5432` reaches `db:5432` as the host sees it). A port another program already uses is
refused, not taken. A forward goes through robotou's server on the host, on the connection the
workspace uses: robotou listens here and each connection to the port is made by the host; a
lost connection is made again by the next one, and `remote forwards` shows what went wrong with
the last connection (the host refused it, say). A profile's `forwards` are started when its
workspace opens; all forwards stop on `remote close`, `ssh disconnect` or another host. The
status line shows `forwards up/total`.

While a remote workspace is open:

- sessions keep the local project, so the next start opens it as before;
- the terminal panel is on the host: showing it (Alt+4) opens a terminal there, and Alt+T or
  `term new [name]` opens another (`<profile> (remote) 2`, … each its own kept session). Local
  sessions restored from the last run stay until closed. While the workspace reconnects, an
  empty panel waits instead of starting a local shell. If you kept only the second remote
  tab, resuming brings back just that tab;
- `remote terminal` opens a sub-tab `<profile> (remote)` in the terminal panel: the workspace's
  own session, `robotou-<profile>-<folder>-<hash of the root>` (two folders on one host never
  share one), kept by robotou's server on the host and shown on the workspace's connection (no
  extra `ssh`). What runs in it keeps running if the connection drops. Its sub-tab says
  `(connecting…)` while an attachment is on its way. Input is queued up to 4 MiB without holding
  up the screen, including input typed before the first attachment; a write that would cross the
  limit is refused whole and reported. Its sub-tab makes up to 3 quick reattach tries (1 s
  doubling) and may show `(ended)` while the host is still away; the workspace connection alone
  keeps trying about once a minute. When that connection comes back,
  the sub-tab reattaches once to the same session by itself. `remote terminal` later, even after
  `detach`, also reattaches to it. **Alt+W**, **×** or `term close` on a connected terminal
  ends that shell and its running commands. Reusing its tab name starts a fresh shell.
  Closing a disconnected tab cannot reliably end the remote shell; check **Session manager**
  after reconnecting. Choosing **Close terminals** when quitting or typing `exit` also ends it.
  Sessions an older robotou left in tmux on the host are not shown any more: attach to them there by hand
  (`tmux attach`). `remote close` closes the sub-tab and leaves the session running on the host (end
  it with `exit`, in the session manager, or with `robotou server kill <name>` there;
  `robotou server interrupt <name>` types Ctrl+C into it);
- `remote server install` puts robotou's server on a host that has none, or upgrades one too old
  for this robotou (robotou suggests it once when you connect to such a host; a remote workspace
  needs the server): the confirm box shows the source and install path (`~/.robotou/bin/robotou`,
  no root). Once you agree it appears as a cancellable job.
  Upgrades replace the executable without stopping the server or reconnecting a working SSH link.
  Compatible connections keep using the daemon that owns their terminals and drafts. It exits
  after 60 idle seconds with no clients, terminals, kept processes or unsaved shared drafts.
  The next daemon starts from the new file. An incompatible protocol uses a separate daemon
  and leaves the old sessions with their original server. For a platform without a published
  build, build robotou on the host and put it on the `PATH` or in `~/.robotou/bin`. It takes the latest stable release for the host (a static build for Linux x86_64 or arm64,
  or Windows x86_64, see below). The client looks up the archive URL and SHA-256 on GitHub.
  The host tries to download it directly with curl or wget on Linux, or curl.exe on Windows.
  It verifies the archive before extracting the executable with tar and checks that the program runs before replacing the old file.
  First installs and incompatible connections are probed again automatically.
  If the host cannot fetch, verify or run that package, the client downloads and verifies the same release.
  When the installed executable supports incremental transfer, robotou compares block hashes
  and uploads changed data over SFTP. The host reconstructs a new file alongside the original.
  Older installations, builds over 256 MiB
  and changes saving less than 10% use full uploads. A failed reconstruction or checksum mismatch
  falls back to a verified full upload. Cancelling leaves the running server alone.
  `remote server install --from <archive>` takes the build from a release archive copied here
  instead (the host's `robotou-<target>.tar.gz`, checked against the `SHA256SUMS` beside it), so
  neither this machine nor the host needs to reach GitHub.
  For an online deployment, `remote server install --lsp rust,python` also prepares the listed
  language servers for your account on that host. Review the host and languages before confirming.
  It checks the host PATH and robotou's shared copies after deploying the server. No project needs
  to be open. Plain installs, automatic upgrades and `--from` do not request language tools.
  Stopping during language setup or a missing prerequisite does not undo the server installation
  or completed tools. To retry just one tool, open a folder there and use `lsp install python`;
  do not redeploy a running server just to add a language.
  **Kept up to date:** before a folder opens on a host, robotou compares the commit its server was
  built from with the latest stable release, once per host each time robotou runs. When they differ,
  the confirm box offers the upgrade and the folder opens
  either way; nothing is downloaded unless you agree, and a no is not asked again until robotou
  restarts. With `[update] server = "always"`, a server that runs no terminals is updated
  without asking and the folder opens after; one that runs terminals is left alone and the
  status line offers `remote server install`. A server built by hand (which knows no commit) is
  never touched, the check gives up after 10 seconds, and `[update] server = "never"` turns it
  off;
  `remote server remove` (asked in the confirm box) stops that server, ending the terminals it keeps, and
  deletes what install put there;
- a full-screen program in it takes Esc; robotou's shortcuts still work, and the hint line
  says so: Alt+4 leaves the terminal panel, Alt+A opens the actions;
- the git panel shows the repository on the host: log, changes, diffs, staging, commit and push
  all run there (started by robotou's server on the host; never prompting), and changed files are
  coloured and badged (M, A, U, D; ● on a folder holding changes) in the files tree. A repository whose top level is above the workspace root works
  too. The editor's change marks in the gutter come from git on the host as well;
- `term run <command>` types the command into the remote terminal (opening it when needed), so it runs
  on the host in the project root under your login shell, with its PATH (`~/.cargo/bin` and the
  like). It is never run in a local shell: without a connection it is refused with the reason;
- a SQLite database in the workspace opens from the files tree (Enter or a click: `.db`,
  `.sqlite`, `.sqlite3`, `.db3` go to a SQL console, not the editor), from the connection form
  (`+ new connection` in the db panel, or `sql new`), or with `sql connect <path>` / `sql create <path>` (relative to
  the workspace, or under its root on the host): robotou fetches a copy into the cache
  (up to 512 MB) and opens it; after each write (with no transaction left open) the copy is
  sent back with the same conflict check as your saves. Connecting again uses the open copy;
- new panes start in the local project;
- Agent file tools use the SSH host and its root. Shell commands default to the local machine.
  `read_file` copies the host's file into the cache (as opening it
  does); `write_file` and `edit_file` write that copy and save it to the host with the same
  conflict check as your saves, and the agent is told whether the host has it; `list_dir`,
  `search_text` (the same search as locally), `git_status` and `git_diff` run on the host,
  through robotou's server there. With **Commands in workspace**, `run_command` runs on the host
  in the workspace root under your login shell as a **kept job**. If the connection
  breaks, the command keeps running and the agent is told its job id, which `job_output` reads
  later (whether it still runs, its exit code, the last lines); a timeout stops it and what it
  started. On the host, `robotou server jobs` lists the jobs and `robotou server logs <job>
  [--follow]` shows one's output; jobs are kept 7 days after they end, with up to 16 MiB of
  output each (the oldest part goes first), and do not survive a reboot of the host. `get_diagnostics` lists what the language servers on the host report for the files open in
  the editor, as locally. The
  approval preview of an edit to a file the agent has not read says so, since the host's text
  is fetched only when you approve;
- `ssh disconnect`, or connecting to another host, closes the remote workspace.

**Windows hosts** (OpenSSH Server for Windows, with its default shell `cmd`) open as terminal and
files workspaces. robotou notices a host without `sh` and asks it again as Windows. Give the root as
`C:\work\app`, `~\src` or a folder under your profile. The files tree, editing and saving,
`remote server install` (`%USERPROFILE%\.robotou\bin\robotou.exe`, Windows x86_64) and
`remote server remove` work as above. The terminal is kept by robotou's server and runs PowerShell
7 (`pwsh`) when it is installed there, `cmd` otherwise. The files go through the server, and the git panel, language servers (found on the
host's PATH, `<name>.cmd` too), the debugger, and the agent's `search_text`, `git_status` and
`git_diff` work too. With **Commands in workspace**, Agent uses `cmd` on that host. A host whose default shell is PowerShell is not supported yet.
Upgrading a server that is running there moves the old `robotou.exe` aside (Windows renames a
running program but does not replace it); the next install or `remote server remove` deletes
it.

## Language servers

Robotou checks up to 4,096 project paths for source files and project markers.
Open a file outside that scan to trigger detection for it. Run `lsp scan` to check again.
There is no need to register languages one by one.

Settings → Language servers shows the installation policy, installation root and
**Language overrides**. Select a language to reveal its options. The selection only
changes the view. Choose **Auto-detect** or press Delete on the picker to collapse it.
**Ctrl+F** finds hidden options such as `lsp.powershell.command` too.

**Installation folder.** Under Settings → Language servers, set the absolute
installation root, or edit the user profile on the machine running the tools:

```toml
[lsp]
install_root = '/srv/my-tools/lsp' # Windows example: 'D:\My tools\lsp'
```

Restart the app or the host's robotou server after changing it. SSH uses
the remote user's profile, never the client's directory or a project file.
Empty or unset keeps the existing `<data_dir>/lsp`. Choose a dedicated local
directory you own. PATH and explicit commands take precedence. Existing
installations aren't moved; switching back restores discovery. Upgraded
hosts check ownership of custom installations before use or removal.
Older unmarked installs in the default directory remain discoverable;
inspect and move those aside manually before replacing them.
Old servers retain their default path until upgraded.


The language is detected from the extension, then names such as `Dockerfile`, `Makefile`,
`CMakeLists.txt` and `.bashrc`, then a `#!` line, then an Emacs or Vim modeline near the start or
end. Unknown files stay plain text. The detected language is shown in the status bar and is sent as
the LSP `languageId`.

| Language | Default command | Robotou install |
| --- | --- | --- |
| JX | `robotou jx-lsp --stdio` | Built in for .jx files |
| Rust | `rust-analyzer` | Pinned official release: Linux, macOS, Windows; x86-64 and Arm64 |
| Python | `pyright-langserver --stdio` | npm: `pyright` |
| TypeScript / JavaScript | `typescript-language-server --stdio` | npm: `typescript-language-server`, with `typescript` beside it for projects that have none |
| C / C++ | `clangd` | Pinned official ZIP: Linux/Windows x86-64; macOS x86-64/Arm64 |
| Go | `gopls` | `go install` |
| TOML | `taplo lsp stdio` | Pinned official release: Linux, macOS, Windows; x86-64 and Arm64 |
| JSON | `vscode-json-language-server --stdio` | npm: `vscode-langservers-extracted` |
| YAML | `yaml-language-server --stdio` | npm |
| Bash | `bash-language-server start` | npm |
| PowerShell | `pwsh` with `Start-EditorServices.ps1 -Stdio` | Pinned PowerShell Editor Services release for Linux, macOS and Windows |
| Ruby | `ruby-lsp` | PATH |
| PHP | `intelephense --stdio` | PATH |
| CMake | `cmake-language-server` | PATH |
| Vue | `vue-language-server --stdio` | PATH |
| Svelte | `svelteserver --stdio` | PATH |
| Kotlin | `kotlin-language-server` | PATH |
| Swift | `sourcekit-lsp` | PATH |
| Haskell | `haskell-language-server-wrapper --lsp` | PATH |
| Terraform | `terraform-ls serve` | PATH |
| LaTeX | `texlab` | PATH |
| Typst | `tinymist` | PATH |
| Elixir | `elixir-ls` | PATH |
| Markdown | `marksman server` | Pinned official binary: Linux, macOS and Windows |
| HTML | `vscode-html-language-server --stdio` | npm: `vscode-langservers-extracted` |
| CSS | `vscode-css-language-server --stdio` | npm: `vscode-langservers-extracted` |
| Lua | `lua-language-server` | Pinned official tar.gz/ZIP: Linux/macOS x86-64/Arm64; Windows x86-64 |
| Java | `jdtls` | Install JDT LS and Java separately |
| C# | `omnisharp --languageserver` | Install OmniSharp and .NET separately |
| Dockerfile | `docker-langserver --stdio` | npm |
| SQL | `sqls` | `go install` |
| Zig | `zls` | Pinned official ZIP on Windows Arm64; other targets are manual (their assets use xz or have no supplied pin) |

For `.ps1`, `.psm1` and `.psd1`, install PowerShell 7 (`pwsh`) on the project host.
Robotou can install [PowerShell Editor Services](https://github.com/PowerShell/PowerShellEditorServices#standard-input-and-output).
An explicit command runs as configured. Entries marked PATH require an existing server on the project host.

A server already on PATH always wins. Without internet, see
[Installing robotou](install.md#language-servers) for what to copy and where. With the default
`[lsp] install = "ask"`, the first missing, installable server opens a project choice.
The dialog shows the folder, target host and proposed packages. Use Tab or the arrow keys and
Enter, or click a button. Enter initially selects **Later**.

| Choice | Result |
| --- | --- |
| Allow | Install the missing packages and automatically install future missing servers in this project |
| Do not download | Remember the refusal and skip automatic installs and prompts here |
| Later or Esc | Save nothing. A new project session can ask again |

Open **Edit → Manage language servers**, click the language status menu, or run `lsp manage`.
The list shows the active machine, package status and the version pinned by this Robotou build.
A running process may keep using an earlier version until you restart it with `lsp restart`.

| In the language server list | Key |
| --- | --- |
| Choose a language | ↑ / ↓, Page Up / Page Down, or click a row |
| Filter by language or package | Ctrl+F, type, then Enter to return to the list |
| Recheck this computer or the SSH host | F5 |
| Review installation or update to the pinned version | Enter |
| Cancel a pending installation, including other languages sharing it | x |
| Review removal of a verified Robotou copy | Delete |
| Clear the filter or close the list | Esc |

Click the corresponding hint for the same action. Confirmations list the affected languages
and default to Cancel. The jobs list tracks background work after you close the picker.
SSH checks run on the host. A PATH match there takes precedence over a private installation.
Installing a new pin leaves older version folders alone. Manual actions keep your project choice.

Run `lsp project` or use **Edit → Project language server downloads** to change the choice.
`lsp` shows the current choice. Decisions are stored locally under `<data_dir>/lsp-projects`.
Local folders are independent. SSH choices use the destination, profile and remote root, independent
of the local cache. A saved refusal still permits manual installation.

Explicit `install = "always"` keeps automatic per-file installation, and `"never"` disables
automatic installation. Both override the project setting. Exclude an individual language with
`[lsp.<language>] install = false` in Settings or your user `config.toml`. A custom
`[lsp.<language>] command = [...]` is never replaced; `enabled = false` disables it.

Each account shares the installed programs across projects and Sessions on the same machine.
Robotou stores them under `lsp/<server>/<version>/` in that user's robotou data folder, not in
project directories. Each project still starts its own process with its own document and diagnostic
state. Concurrent installs on an updated host wait for the same package and reuse a runnable
launcher of the requested version. `lsp uninstall` removes that shared copy, including any other
languages provided by the same package; it never removes a program on PATH.

Package installation runs on the machine where the language server will run. Go must already be on that installer's PATH. For npm on Unix,
robotou first uses a usable `node` and `npm` pair from the installer's PATH. Otherwise it supports
an already-installed fnm **default** selected by `FNM_DIR`, or by fnm's conventional user data
location; it follows only the `aliases/default` runtime and does not scan other installed versions.
The selected Node path is kept with private, runtime-aware launchers, so the installed server can
start later with a minimal PATH and without fnm shell initialization. This npm discovery and
launcher setup changes only child process environments; it does not source shell startup files,
edit shell dotfiles, install a Node runtime or fnm, use sudo, or install global npm packages. Other Node version managers and
platform-specific layouts are not implied by this support. If discovery fails, the error means the
installer's environment could not find usable tools; install them yourself or arrange that
environment, rather than assuming npm is absent from the whole machine.

In a remote workspace, npm and Go installation requires a host robotou server with package-install
support. An older server reports that missing capability separately from an npm/Go discovery
failure and suggests either installing the language server manually or upgrading with
`remote server install`. Upgrading is not required for pinned release servers, whose verified
copy/download fallback remains available. Do not upgrade unconditionally just to retry discovery:
an upgrade stops the hosted robotou server and terminates terminals it is hosting (kept jobs
continue), so first distinguish an old-server capability error from a missing-tool error.

When a workspace opens, robotou checks up to 4096 entries in the background.
It uses names such as `pyproject.toml`, `go.mod` and source file extensions, not
source contents. It looks for tools on the execution host, never using the local
PATH to guess what is installed over SSH. Run `lsp recommend` to review the
missing packages and approve them together, or `lsp scan` to refresh after
adding files. The explicit `lsp scan` command stays read-only. Opening a project with a
saved approval queues each missing package once. Disabled languages, custom commands,
manual-only installers and `never` are respected. Cancel leaves the project alone.

`lsp` names the target and lists every default and its state. A language not yet checked on a
remote host is marked as such, not inferred from this computer. `lsp install <language>`, `lsp uninstall <language>`,
`lsp cancel <language>` and `lsp restart` are available from the palette. Installation runs in the
background and errors can be retried.
Ctrl+Space completes, Ctrl+Q shows documentation, Ctrl+B jumps to a definition,
Alt+F7 finds usages, F2 renames, and `editor format` formats.
With the mouse: a double click selects a word and a triple click its line; Ctrl+click opens a
URL, or else jumps to the definition of the name under the pointer (as Ctrl+B); resting the
pointer on a name for a moment shows its documentation there, until the pointer moves or a key
is pressed (`[ui] tooltips = false` turns that off with the tooltips). Completion also opens as
you type a name, from its second letter. A completion that is a snippet (for example
`answer(${1:x})`) inserts its text with the first field selected: type over it, Tab goes to the
next field and Shift+Tab back, and the last Tab (or Esc, or moving out of the field) ends it.
Completion and parameter help pop up on the characters each server declares (`.`, `(`, …).

### JX

Open [main.jx](../examples/jx/main.jx) to start the embedded JX 0.16.0 server.
Editing works offline. Look for **JX LSP ✓** on the status bar. Click it and choose **Complete**
to request suggestions without a shortcut. In **Manage language servers**, Ctrl+F finds
`JX LSP` and Enter on the built-in entry shows help.

SSH workspaces use the remote Robotou executable. If the host lacks the embedded service,
the client offers completions for the current file without reading imports on the client.
The status bar shows **current file only**. For cross-module support, update Robotou on
the host and reconnect, or set `[lsp.jx]` with `command = ["jx", "lsp", "--stdio"]` for a host with JX.
Set `enabled = false` to keep just the syntax highlighting.

- Type `result.` for fields or `JSON.` for methods. Ctrl+Space requests suggestions.
  Use arrows to select, Tab to accept and Esc to dismiss. Standard library completions can add imports.
- Complete relative paths after `from "./` and exported names inside the import braces.
  Unsaved buffers take precedence. Ctrl+B or Ctrl+click on `double(21)` opens `twice` in math.jx.
  Ctrl+Q shows documentation. A call shows parameter hints.
- Alt+F7 finds usages. F2 on an alias changes its local uses. F2 on the export updates
  importing files while keeping explicit aliases. Review edited buffers before saving.
  Dynamic properties and complex destructuring may not resolve.
- Use the editor outline, diagnostics, quick fixes and `editor format` as for other languages.

Reference search and rename also check unopened importers in the workspace.
Discovery respects ignore files and skips hidden folders, vendor, target and node_modules.
It checks up to 20,000 entries, 24 levels, 512 importers and 8 MiB of JX source, up to 1 MiB
per file. Open additional callers before a large rename. Robotou applies remote edits together.
If any file is missing from the local cache, open it and retry the rename.

## Debugging

Debugging uses gdb's own Debug Adapter Protocol server (`gdb -i dap`), so it needs GDB 14 or
later on PATH. Build the program with debug info first (`cargo build` does), then:

| Key / command | Does |
| --- | --- |
| F9 | Sets or clears a breakpoint on the cursor line |
| `debug <program> [args…]` | Starts the program (path relative to the project) under gdb |
| F5 | Continues; with no session, starts the last program again |
| F10 / F11 / Shift+F11 | Step over / into / out |
| Shift+F5, `debug stop` | Stops the program |
| `debug pause`, `debug show` | Pauses it; shows the Debug pane |

Breakpoints show in the editor's gutter: `○` until gdb finds code at the line, then `●`. The
paused line gets `▶` and a tint, and the editor goes there when the program pauses. The Debug
pane lists the stack, the selected frame's variables, the breakpoints and the program's output.
Enter on a frame shows its variables and place, on a variable expands or collapses it, and on a
breakpoint opens its line. Registers load only when asked for (Enter on their row). Breakpoints
are kept between runs, not between sessions of robotou.

In a remote workspace, gdb runs on the host (through your login shell, in the workspace's root
there), so gdb and the built program must be on the host: build there first, e.g. in the remote
terminal. Paths are mapped both ways, so breakpoints set in the cached copies work, and stepping
into a file you have not opened fetches it.

The host's robotou server keeps gdb running when the connection is lost. The Debug pane and the
status line say that the session is waiting; stepping, continuing and looking at variables are
refused until the host is back, breakpoints can be changed, and `debug stop` works. The workspace
connection keeps trying after its quick retries; when it reconnects (or you type
`ssh connect <host>`), the same session goes on where it was, with the output of the time between. If the host's
robotou server restarted or gdb ended meanwhile, the pane
says that the session ended; F5 starts it again. Without a connection for two hours the host ends
it. `debug stop`, closing the remote workspace and quitting robotou end it too. When gdb is still
starting, leaving waits up to one second for the host to answer and stop it; without that answer,
or after closing or quitting without a connection, it can remain on the host until those two hours
pass. With an older robotou server on the host a lost connection ends the session, as before.

## Agent

Drag a workspace file from Files to the built-in Agent, or use **Add to Agent draft** in the context menu.
For a batch, mark files in **File → Open file…**, press **F6** to review all paths, then **a**.
This keeps the active chat's input and adds references in mark order, including paths hidden by the filter.
The [draft](architecture/desktop-picker-agent.png) stays unsent. Identical references appear once.
Use **F6** or **Shift+F6** in Agent, or click **‹** or **›**, to [page through references](architecture/desktop-picker-agent-next.png).
If any selected files have unsaved edits, [choose a version](architecture/desktop-picker-versions.png)
for the listed files. The rest keep their saved versions. The default is **Cancel**.

| Choice | Result |
|---|---|
| **s** Saved copy | Attach the saved file as `@file`. Subsequent disk changes can invalidate it. |
| **e** Editor text | Capture `@editor` text at confirmation, up to 200 KiB per file. Later edits and saves leave the snapshot unchanged. |
| **Esc** | Cancel the batch and return to the selection. |

Re-adding the same path replaces its earlier version in the current chat. Neither choice saves or sends anything.
To quote a smaller excerpt, select it in the editor and choose **Add selection to Agent draft**.
Click a reference for a preview or × to remove it. The Agent context menu can preview or remove the last reference.
Enter in the Agent input submits the draft. Images contribute metadata only.
For SSH references, first open and sync the file. Changes to file size or modification time require adding it again.

### Preview a draft image

Click [`@image`](architecture/desktop-agent-image-draft.png) to see a PNG, JPEG or the first frame of a GIF.
The desktop opens a workspace tab. In the terminal the preview opens over the workspace.
Press **1** for actual pixels or **F** to fit. Clicking the same reference again keeps the open tab's zoom.
An SSH preview uses the synced copy and stops when disconnected. It does not fetch a newer version.
Other image references show metadata. The model receives only the path, format, dimensions and file size.

### Quote a Git diff

In a read-only diff, select a single range and press **a** or choose **Add selected diff to Agent draft**.
With no selection, **a** captures the entire displayed diff. Select a smaller range if it exceeds 200 KiB.
Click [`@diff`](architecture/desktop-agent-diff-draft.png) to review the captured text with highlighting.
Adding the same quote twice keeps a single copy. The draft waits for you to send it.
In an editable patch file, **a** still types a letter.

### Provider settings

Preset providers are `claude`, `openai`, `ollama`, `gemini` and `openrouter`. Their usual credential
variables are `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, none for local Ollama, `GEMINI_API_KEY` and
`OPENROUTER_API_KEY`, respectively. Choose a model your endpoint supports with `agent model <id>`.

The chat and default-provider pickers omit missing credential sources.
Select Ollama explicitly in the provider wizard or configure `[providers.ollama]` for a local endpoint.
The picker does not contact providers or run key commands. Use the wizard to check a connection.

Click ⚙ in the Agent or Mail Agent header to open **Agent settings**.
Choose a default provider,
effort and tool limits, or click **Set up an agent provider…** to configure a model
and credential source. You can also run `settings agent-panel`.

The provider wizard sets one up without editing TOML: `settings providers`, or `p` in the
Settings box. Pick a provider (a preset, or any OpenAI-compatible server), its model and where
its key comes from: pasted (saved to `<config dir>/keys/<provider>.key`, readable by you only),
an environment variable, or a command. `t` sends one short request to check the endpoint, the
model and the key before anything is saved; `d` also makes it the default provider. Enter writes
`[providers.<name>]` into config.toml, keeping your comments and other settings. config.toml
never holds the key itself. Like other settings, it applies after a restart.

Custom OpenAI-compatible endpoint:

```toml
[providers.local]
kind = "openai"
base_url = "http://localhost:1234/v1"
model = "your-installed-model"
api_key_env = "" # no key; otherwise give the environment variable name, not its value
```

Instead of keeping a key in an environment variable, a provider can get it from your password
manager with `api_key_command`, a command that prints the key on its first line. It runs without
a shell and must not ask for input (it gives up after 15 s). It runs the first time a request
needs the key, and the key then stays in memory only; robotou never writes or logs it. A rejected
key (HTTP 401/403) makes it run again once, for rotated keys.

A key file works the same way: `api_key_file = "~/.config/robotou/keys/openai.key"` (what the
wizard writes for a pasted key). Its first line is the key. On Unix it must be readable by you
only (`chmod 600`), or robotou refuses it. A 401/403 reads it again.

The order is: the environment variable, when set, then `api_key_file`, then `api_key_command`.

```toml
[providers.claude]
api_key_command = ["pass", "show", "robotou/anthropic"]
# 1Password: ["op", "read", "op://Private/Anthropic/credential"]
# GNOME keyring / KWallet (Secret Service): ["secret-tool", "lookup", "service", "anthropic"]
```

Use `agent new [provider]`, `agent provider <name>` and `ask <text>`. `agent new` and `ask` show
the agent panel and focus it, from anywhere; inside the panel Alt+T opens a new chat too. A chat
keeps the provider and model it was made with, also when a session brings it back.
Click the model row or choose **Switch model…**. The list pairs each available provider with its
configured model. Pick a row to switch both, or type a model ID and press Enter to use the current
provider. Esc cancels. Finish or stop a running task before switching.
Mentions attach `@file path`, `@selection`, `@problems`, `@terminal`, `@page` or `@sql` (the open
database, the SQL draft and the first 50 rows of your last result).

**Personal tools in the workspace Agent.** Enable the relevant add-on under **View**.
These tools stay on the client's profile, including in an SSH workspace.
Project files and commands still follow the active workspace.

| Ask the Agent | What happens |
| --- | --- |
| Find matching titles | `personal_list` returns up to 50 IDs, titles and dates per module. The query matches titles only. |
| Read this message | Open it in Mail first. `personal_read` shares its text without attachments under the selected permission mode. |
| Read one memo or a task note | Review the title and record ID before sharing the body with this chat's model. |
| Save a memo | `memo_save` creates a memo or replaces one by ID with the approved title and Markdown. |
| Add a meeting | `calendar_save` uses the linked Outlook calendar by default. Request local only to opt out for a new item. |
| Reschedule a meeting | Provide its ID, title and start. Use the calendar editor for recurring events. |
| Update a task | `todo_save` edits the title, due date and priority. `todo_complete` completes or reopens it. |
| Send a message | `mail_send` uses the selected unlocked account and submits plain text to its outbox. |

Titles and dates can reach the configured model automatically. Treat these as private data
when choosing a provider. Mail searches cover the current loaded folder. Calendar dates are
series starts. The personal tools do not issue shell commands or log in on your behalf.

In manual mode, review each [individual operation](architecture/desktop-personal-review.png).
**Enter** allows that operation once. **Esc** declines it. **Full access** also covers reading bodies,
saving changes, completing tasks and sending mail. If the selected message or record has changed,
request a fresh review. **Sending** queues the approved recipient list, subject and body immediately.
Check **Outbox** for undo and delivery status. A queue receipt does not confirm delivery.

The existing sync settings govern calendar and task writes. A successful local save can still
be pending cloud upload. Open **Sync center** to check the calendar status.

**Project tools** can read project files automatically. Edits, shell commands and network tools follow the selected permissions.
Review the diff or exact command before approving. `agent log` shows the current chat's tool log.

### Chats and workspace access

Open **All chats…** from the Agent toolbar or type `agent chats`. The list includes open sessions.
Idle chats move with you. A chat with a running task or an attached draft stays in its original
session. Select it in **All chats…** to return there.

Agent saves your chat history and model choices in `~/.robotou/sessions/chats.json`.
With `ROBOTOU_HOME` set, the location is `$ROBOTOU_HOME/sessions/chats.json`.
On first use it imports the previous data folder's `agent-chats/chats.json` and keeps the original.
Both files can contain sensitive messages and attachments. Restarting clears workspace access and automatic approval.

- New chats start on **Local**. Commands use Robotou's launch directory by default.
  If it is unavailable or the filesystem root, the default is your home folder.
  Workspace tools and references require selecting a session.
- To override the command directory, run `agent local <folder>` or use **Choose local folder**.
  **Ctrl+Enter** selects a folder and **Esc** cancels. If the chosen folder disappears,
  the command card waits for you to choose another one.
- To work in an open session, click the target next to the model and select the session by name,
  or run `agent workspace <session>`. Selecting an SSH session grants this chat access to that
  workspace. Commands, file tools, Git and diagnostics use the selected workspace.
  The command card shows the session, host and directory. A disconnected host blocks execution.
- Select **Local** or use `agent remote-off` to revoke access. Already started commands may keep
  running. The chat retains earlier messages. Local shell commands can still use the network.
- To read a job with `job_output`, select the machine where it started.
  Terminal sessions and plugin jobs keep their own targets.

### Agent input

The highlighted tab shows the active chat. Check the target and model just below the tabs.
Your messages have green headers and replies have blue headers. **Copy** in a header copies
the original message, including Markdown. Click a tool row to inspect its arguments and result.
Draft attachments sit above the text. Click a file name to preview it or **×** to remove it.

Use the controls below your message or open **Agent actions** with **Ctrl+Space**.
Narrow layouts move extra controls to **⋯**. Enter a shortcut on its own line and press **Enter**.

| Control | Shortcut | Action |
| --- | --- | --- |
| **+** | `@` or `/attach` | Add the current file, selection, files selected in the tree or a diff. Review references before sending. |
| **Model** and **Effort** | `/model` and `/effort` | Choose the model and reasoning effort. |
| **Local** or the session name | `/workspace` or `/local` | Select a session or choose a local directory. |
| **Manual** or the current permission | `/permissions` | Review permissions or request automatic approval. |
| **⋯** | `/` | Open actions, including `/new`, `/chats` and `/review`. |
| **↑** and **■** | **Enter** and **Esc** | Send or stop a streaming reply. **Shift+Enter** inserts a newline. |

Type `/` at the start of a draft or `@` before a word to see suggestions. Use ↑/↓ and Tab,
or click a suggestion. Enter completes a partial match. An exact command runs on Enter.
Esc closes the suggestions first. File suggestions require workspace access and cover up to
5,000 local files or files already synchronized to the SSH cache. Choosing a file adds a reference.

During a reply, **Enter** or **↑** in the footer queues up to five follow-ups. Each starts
after a normal reply in the same active chat on the same target. Click the queue row or press
↑ in an empty composer to take the oldest message back for editing. Stopping the reply,
switching chats or changing targets pauses automatic delivery. A failed attachment stays queued.

Unsent text is saved with chat history. After restart, queued text remains paused for review.
Reattach any files or selected text before sending. Draft attachments and grants are not saved.

### Review commands

**Manual** is the default. Use **Tool permissions** to choose how to handle pending and future calls.

- **Auto shell** (`agent auto`) allows shell commands, including writes, deletion and network access.
- **Full access** (`agent full` or `/full`) also allows file tools, web requests, plugins, MCP,
  personal data changes and sending mail. Confirm the target and directory once.
  Account locks, input validation and file version checks still apply. Select a workspace separately.
- **Review tools manually** (`agent manual` or `/manual`) ends automatic approval.
  Changing the target, closing the chat or restarting also clears it. Started work can continue.

The [command card](architecture/desktop-agent-command-review.png) identifies the local or SSH host,
shell invocation, actual working directory and timeout. The default is 60 seconds. The allowed range is 1 to 600 seconds.
Check every line before approving. A single request can contain several shell commands.

- **Retry review** requests a new check after a connection failure. Review the result separately.
- With the prompt empty, press **d** or right-click **Command details** for a read-only copy.
  Click back in Agent to return. Use **Page Up** to scroll through a long card.
- Press **Enter** or click **Run once**. In manual mode each request needs its own approval, even for an identical command.
  Press **Esc** to reject it or **r** to give a reason. A disconnected SSH workspace needs a new review after reconnecting.
- Right-click **Action history** in Agent or run `agent log` to see the [most recent decisions](architecture/desktop-agent-command-history.png)
  first. Each command entry summarizes the request, target, timeout and result. Elapsed time starts at approval.
  Click the command in chat to inspect its output. An exit code of zero indicates success.
  If a job loses its connection, check **Sessions** before retrying. It may still be running.

### Review multiple files

The [checklist](architecture/desktop-agent-batch.png) opens when a reply requests approval for
two or more independent file changes in a local or SSH workspace. Each needs a valid preview and a distinct path.
Repeated paths, mixed tools and incomplete previews use the regular cards.

| In the checklist | Action |
|---|---|
| **↑** / **↓** or click a path | Inspect that file. Large previews show up to 40 rows and indicate omitted rows. |
| **d** or **Full diff** | Open the complete proposed diff in a read-only editor tab, keeping the current selection. |
| **Space** or click the focused checkbox | Mark or unmark this file. Initially nothing is marked. |
| **Ctrl+Z** | Undo the last change to the selection. |
| **Enter** | [Check all paths and decisions](architecture/desktop-agent-batch-confirm.png) without writing. |
| **Esc** | Return to the checklist from confirmation, or leave the checklist for individual cards. |
| **Ctrl+S** on confirmation | Apply marked changes once and reject the rest. No marks means reject all. |

Each file is checked immediately before writing. A failed write leaves earlier successful changes in place.
### Undo and redo Agent edits

Right-click the Agent pane and choose **Local file changes** or [SSH file changes](architecture/desktop-agent-ssh-undo.png).
The command `agent history` opens the same view.
The [file list](architecture/desktop-agent-history.png) shows the latest successful edit for each path in this chat.
The highlighted diff compares the two recorded versions in the direction of the proposed change.

- Use **↑** and **↓** or click a file. Press **d** to open the full diff in a read-only tab.
- Mark files with **Space** or click the focused checkbox. **Ctrl+Z** reverses a selection.
- Press **Enter** to [check the affected paths](architecture/desktop-agent-history-confirm.png).
  **Esc** goes back one step. Only **Ctrl+S** or **Confirm decisions** saves changes.
- Open the list again to [redo](architecture/desktop-agent-history-redo.png) a change. Undo and redo can be mixed.
  The app checks the workspace, file path, disk and open editor again before each write.
  A conflict skips that file and leaves earlier successes in place. Inspect the [individual results](architecture/desktop-agent-history-result.png).

For SSH, review the host and project on the confirmation screen. Each change is tied to its original connection.
Robotou checks the host file before touching the cache and uploads with the original version check.
Wait for the host to confirm before reopening history. After reconnecting, old entries cannot write to the new connection.
If a save loses its reply, check the SSH sync status before retrying. The journal can still hold a pending upload.

This history covers local and remote UTF-8 files. Newly created files are kept. Files with unsaved edits at approval,
multiple open editors or either version above 1 MiB are kept too. Each chat holds up to 24 paths and
4 MiB of text across both versions, evicting older entries first. The snapshots stay in memory until
the chat closes. They are not sent to the model or saved for session restore.

**Ctrl+Z** in the editor still undoes one edit in the buffer. Save it separately if you want to keep that version.

### Review SSH writes

Check the [host, project and path](architecture/desktop-agent-ssh-review.png) before approving.
The first read runs in the background, including for files you have never opened.
It creates no working copy. During loading you can reject the request. If the read fails,
reconnect or resolve any sync conflict and ask for a new proposal.

SSH file approvals apply once. On [confirmation](architecture/desktop-agent-ssh-confirm.png)
the app reads the host file again and checks the workspace, connection, synced copy and editor text.
Reconnecting or replacing the SSH connection requires a fresh review, even at the same path.
Saving an edited buffer includes its unsaved changes. A new file may only be created at a missing path.
If one proposal is stale, that file is skipped and the other approved changes can still succeed.
Inspect the [per-file results](architecture/desktop-agent-ssh-result.png) before retrying.

### Review individual actions

The [desktop file review](architecture/desktop-agent.png) shows the host, path and changed lines.
For a file with a ready preview, **d** opens its complete diff when the prompt is empty.
Click back in the Agent pane to continue reviewing. The tab retains the proposal as it was reviewed.
Press Enter to approve the first pending call or Esc to reject it. With an empty prompt, press
`r` to give a reason and Enter to send the rejection. The buttons act on their own card.
Where offered, use **Approve all** or `a` to allow the same tool for the rest of this chat.
Later calls to that tool then run without individual reviews.

For a reviewed local write, the app rechecks the file and the editor text before running the tool.
If either has changed, ask for a new proposal. Approving an edit to a buffer with unsaved work
also saves that work. The visible Git pane refreshes after a successful local write.
Double-click a file in **Changes** to inspect the [whole working tree diff for that file](architecture/desktop-agent-diff.png),
including your own edits.

A command runs in your shell in the workspace's folder, as a **kept job** of the robotou server: not
in a terminal, so it cannot ask you anything (a `sudo` password, say). `sessions` lists it while it
runs, with its output. At its timeout it is stopped with what it started, and the agent gets the
output so far; when robotou quits first, it goes on without a timeout, and `sessions` has it when
you are back.

With the mouse: the buttons of a card approve, reject or approve the tool for the chat. A click
on a tool call's line (`✓ read_file a.rs · …`, or an approved or rejected call) shows its
arguments and its result under it, at most 20 lines; another click hides them. Dragging over
the messages selects text and a triple click selects a line. Use **Ctrl+C**, `agent copy` or the
context menu to copy selected text. With no selection, these copy the last reply.
**Copy** on a message copies its original text, including Markdown and code fences.
Use **Copy chat** or `agent copy chat` to copy the conversation, notices and tool summaries.
Hidden attachment bodies and tool arguments are excluded.

## SQL (SQLite)

Right-click the table you want to inspect. The menu targets that row.
Console actions depend on the connection, query, transaction and result selection.

Database file completion and relative open and create paths start in the active workspace.
SQL works in the **DB box**: the **⛁ DB** launcher of the second toolbar (`db` in the palette, Alt+8 in
the JetBrains keys, View → Database box, `tab sql`) opens it over the screen, with **the db
panel** (the databases and their tables) on the left and the **consoles** as tabs on the right.
Esc, a click around it or the launcher again closes it; its consoles, drafts and connections stay
for the next time and are saved in the session. Each console has its database connections and one
editable draft. `sql …` commands go to the focused console (or the db panel); from anywhere else
to the console used last, which opens the box and gets focus. The box always has a console: a blank
one is there until something opens, and the last one closed gives way to a blank one. A `.db`
opened from the files tree gets a console of its own in the box. Closing a console whose draft is
not empty asks in the confirm box first. `stack next` and `stack prev` go
through the consoles, and `focus left` and `focus right` move between the panel and the consoles.
A session saved with the old SQL tab, or with consoles in the code tab, opens
them in the box, with their drafts and connections.

Click a SQLite file in Files to open its console and see its tables in the DB panel.
Opening the same file again keeps your draft. Press F5 in the panel to refresh the schema.

Use the File field of **New connection** or `sql connect` to open an existing SQLite file.
Relative paths start in the workspace. Quote arguments containing spaces in the command palette.

| Example | Meaning |
|---|---|
| `sql connect data/shop.db` | A literal file path |
| `sql connect sqlite://data/shop.db` | A workspace-relative SQLite URL |
| `sql connect sqlite:///tmp/shop.db` | An absolute path |
| `sql connect file:data/my%20shop.db?mode=ro` | A local read-only URI with an encoded space |
| `sql connect "Data Source=data/shop.db;Mode=ReadOnly;"` | A local read-only connection string |

Connections start read-only. Explicit read-only options prevent switching to writable mode.
On SSH, use workspace paths. Use `sql create` with a plain path to create a new file.

With the db panel focused, `sql connect <path>` adds a database to it. Enter on a table opens its
rows as a console tab of the box (`shop.db: people`), or goes to that tab when it is already open;
Enter on a database opens an empty console on it, and `+ new connection` (or `n`) opens the form in
one. F5 lists the tables again; Delete removes a saved connection from `connections.toml` after
asking (press it again; the database file is untouched). Below, "the SQL pane" is a console.

In the desktop console, the highlighted Query or Results label shows where the keyboard acts.
The grid sizes columns from their headers and a sample of rows. Drag a header divider to resize
a column or double-click it to fit the visible rows. The arrows and mouse select the same cells.
Ctrl+C copies the selected value. A failed query keeps its draft. If a later statement in a batch
fails, the grid labels the earlier result. A successful query with zero rows retains its headers.

| Action | Command / key |
| --- | --- |
| Open an existing database, read-only | `sql connect <path>` |
| Reconnect the last path, read-only | `sql connect` |
| Explicitly create a new file (refuses existing paths) | `sql create <new-path>` |
| Close the active database / stop active work | `sql close` |
| Switch database, or list them | `sql use <number\|name>`, `sql use` |
| Add a database with a form (name, file, create, read only, colour), saved and opened | `sql new`, or `+ new connection` in the tree |
| Edit the active database's saved connection / remove a saved one | `sql edit` / `sql forget [name]` |
| Open the demo database (users, issues, commits; made on first use) | `sql demo` |
| Show or hide the tree of databases and tables (it takes the focus) | Alt+B / `sql tree` |
| Move the focus: tree, draft, results | F6 |
| Request writable mode | `sql writable`, then Tab and Enter to enable; Enter alone or Esc cancels |
| Reconnect read-only | `sql readonly` |
| Run the selection, or the statement under the cursor | Ctrl+Enter / `sql run`, or right click / `r` |
| Run every statement (of the selection, or the draft) in turn | Ctrl+Shift+Enter / `sql run-all`, or right click / `u` |
| Cancel current operation | Esc, or `sql cancel` |
| Begin a transaction (writable mode) | `sql begin` (or `BEGIN` in the draft) |
| Commit / roll back the open transaction | `sql commit` or right click / `o` / `sql rollback` or right click / `n` |
| Refresh tables and views | `sql tables` |
| Statements run on this database, newest first; Enter adds one to the draft | `sql history [words]`, or right click / `i` |
| Show or hide the log of statements run this session | Alt+L / `sql log`, or right click / `m` |
| Table structure: columns, indexes, keys, triggers, checks, CREATE | Enter on a `sql tables` row, or `sql structure <table>` |
| Inspect columns only (`pragma table_info`) | `sql columns <table>` |
| Browse a table page by page | `v` on a `sql tables` row, or `sql go <table>`; in the right-click menu, "show all rows" opens the table selected in the tree or list (`sql rows`) |
| Data view: next / previous page | `n` / `p` (results focused) |
| Results: move the cell cursor | arrows (the columns shown follow it), or a click |
| Results: a cell's whole value | rest the pointer on a cell whose value is cut (it shows up to 8 lines) |
| Results: copy the selected cell's value | Ctrl+C (results focused), `sql copy-cell`, or right click on the cell / `v` |
| Results: change a column's width | drag the right edge of its header; a double click on the edge fits it to the header and the rows shown |
| Results: what Enter does on a cell (edit, open the structure, take a history entry) | a double click on it |
| Data view: edit the selected cell (writable mode) | Enter, F2, a double click or `sql edit-cell` (right click / `e`), type, Enter keeps / Esc drops; `sql null` (right click / `l`) sets NULL |
| Data view: add a new row | `+` or Insert |
| Data view: mark the selected row deleted (again: unmark) | Delete |
| Data view: save the edits (shows the statements first) / drop them | `sql save` or right click / `p`, then Tab and Enter / `sql discard` |
| Data view: filter (a WHERE expression; empty clears) | `f`, or `sql filter <expression>` |
| Data view: sort (ascending, descending, off) | `s` (the selected column), a click on a header, or `sql sort [column [asc\|desc]]` |
| Switch query / results focus | F6 |
| Move through result rows / columns | arrows, PgUp/PgDn, Home/End, mouse wheel |
| Copy the result as CSV, JSON, Markdown or INSERTs | `sql copy <csv\|json\|md\|sql> [table]`, or right click / `y` |
| Write the result to a new file | `sql export <csv\|json\|md\|sql> <new-path>`, or right click / `x` |
| Save draft and connection path in the session | Ctrl+S / `session save` |

The draft is highlighted as SQL: keywords, strings and `x'…'` blobs, quoted names, numbers,
comments, parameters (`?1`, `:name`), NULL / TRUE / FALSE and operators. `.sql` files in the code
tab are highlighted the same way.

The draft completes as you type: after FROM, JOIN, UPDATE or INTO the tables and views, after
SELECT, WHERE, SET, ON, … the columns of the statement's tables (then keywords and functions), after
`alias.` or `table.` that table's columns, and keywords and functions elsewhere. The popup opens on
the second letter of a word and after `.`; Ctrl+Space opens it anywhere. Tab or Enter inserts the
selected name (quoted when it needs quotes), Esc closes it. Only the statement the cursor is in is
read. The tables come from the open database, read after connecting, after a CREATE, ALTER, DROP or
ROLLBACK you run, and on `sql tables` (for changes made elsewhere); that read is not in the log.
It keeps the first 1,000 columns (by table name), so in a larger schema later tables complete
without their columns.

The tree on the left (when the pane is at least 60 columns wide) lists the databases: `●` open,
`○` closed, `[W]` writable, `tx` with an open transaction, the active one in bold. Under an unfolded
database are its tables and views; under an unfolded table, its columns with their type, `🔑` in the
primary key, `⚡` indexed and `→ table.column` for a foreign key. In the tree: ↑/↓ move, → unfolds
(and opens a closed database), ← folds or goes up, Enter makes a database the active one, shows a
table's structure or puts a column's name in the draft, `v` browses a table, and `+ open a database`
asks for a path. A click selects a row; a second click folds or unfolds it.

Saved connections live in `connections.toml` in the config folder, written by the connection
form and readable by hand:

```toml
[[databases]]
name = "shop"
path = "/home/me/shop.db"
read_only = true   # sql writable is refused for it
color = "green"    # red, green, yellow, blue, magenta, cyan or #rrggbb
```

The tree lists saved databases even when they are closed (`▸ ○ shop`, in their colour); Enter opens
one. An open database that is saved shows under its saved name, also in `sql use`. In the form,
Tab or ↑/↓ move between fields, Space ticks Create or Read only or opens the colour list. Ctrl+S or Enter
checks the file (it must exist, or must not when Create is ticked), saves the entry and opens the
database, and Esc closes the form. A `connections.toml` that cannot be read is reported and never
overwritten. `sql demo` makes `robotou-demo.db` in the data folder on a background thread the first
time (40 users, 80 issues, 80 commits, with foreign keys, a unique index and CHECK constraints) and
opens it; later it opens the same file, changes included.

Several databases can be open at once. `sql connect <path>` (and `sql create`) opens another one
beside those already open and makes it the active one; a path already in the list is switched to.
The draft, the results, the data view and every command work on the active database; the header
says which (`SQL 2/3`) and how many of the others hold an open transaction. The others stay open as
they are, transactions included, so `sql use` back finds them unchanged; switching clears the
results and is refused while a statement runs or the data view has unsaved edits. `sql close`
closes the active one and moves to another (the last one keeps its path, so `sql connect` reopens
it). The agent's `sql_query` and `@sql` use the active database. Sessions keep the list, reopened
closed.

The draft reuses editor selection, undo/redo, clipboard, find/replace and go-to-line. It is not a file;
Ctrl+S saves the session. Use `--` or `/* ... */` for SQL comments (the generic editor's Ctrl+/ comment
shortcut is disabled here).

A statement with parameters (`?`, `?1`, `:name`, `@name`, `$name`) asks for their values when it
runs: a form with one field each (Tab moves, Enter runs it, Esc leaves it unrun), filled with what
was given for the same name last time. `null` is NULL, `42` and `1.5` are numbers, `'text'` in
single quotes is always text (`'42'`, `'null'`; `''` for a quote in it), and anything else is the
text as typed. In a run of several statements, the run waits at that statement and goes on after
it. The agent's `sql_query` takes no parameters.

When a statement from the draft fails, the place SQLite names is underlined in red (the name in
`no such table: t` when SQLite gives no place), and the error shows in the status line while the
cursor is on it; F8 jumps to it. Editing the draft or running again removes it. Errors show
SQLite's own message (`no such column: nope`).

Statements end at `;` (not inside strings, quoted names, comments, or a trigger's `BEGIN … END`).
Ctrl+Enter runs the statement the cursor is in; on a blank line or comment it runs the nearest
statement before the cursor (the first, above it). A selection runs exactly as selected, and must
be one statement. Run all sends the statements one at a time and shows the last result. It stops at
the first error or at Esc; statements that already ran are not undone unless you began a
transaction first (`sql begin`), when `sql rollback` undoes them. Ctrl+Shift+Enter needs a terminal that reports Shift with Enter; otherwise use
`sql run-all`.

Results retain at most 1,000 rows and approximately 4 MiB of cell/column payload. Truncation is shown
in the status message; strings are quoted so `NULL`, `""` and `"NULL"` remain distinct. Text payloads
are capped at 4,096 bytes per cell and blobs show their byte count. Table columns are clipped to the
available display width (up to 23 cells each); horizontal navigation switches visible columns, not
characters within a value. Full-value inspection is deferred.

`sql copy` and `sql export` write the rows the result holds, so a result cut at 1,000 rows or
4 MiB exports only those (the status line says so). CSV follows RFC 4180 (CRLF, NULL as an empty
field); JSON is an array of objects; Markdown is a table. Cells the result could not hold exactly,
text cut at 4,096 bytes and blobs, are written as `text…` and `<blob N bytes>`, and the status line
counts them. SQL INSERTs refuse such results instead, since running them would store wrong data.
INSERTs go into `query_result` unless `sql copy sql <table>` names a table; `sql export` names it
after the file (`people.sql` gives `people`). Copies also stay in the draft's clipboard, so Ctrl+V in
the draft works without a system clipboard (over SSH, for example); use `sql export` to get them
elsewhere. `sql export` never overwrites an existing file.

Writes require explicit confirmation and the header shows `WRITABLE!`. Cancellation is best effort,
**not undo**: completed writes may persist. Database creation already in progress is not undone by
cancelling.

Statements commit as they run unless a transaction is open. `sql begin` (or `BEGIN` / `SAVEPOINT`
typed in the draft) opens one; the header then shows `● TRANSACTION, N rows changed` until
`sql commit` or `sql rollback` (or `COMMIT` / `ROLLBACK` in the draft) ends it. The count is the
rows your statements inserted, updated or deleted since it began; schema changes count none. While it
is open, disconnecting, reconnecting and `sql writable` are refused (dropping the connection would
roll it back), and quitting asks once more. A failed statement leaves it open; cancelling a statement
inside it makes SQLite roll the whole transaction back, and the status line says so. The data view and
the agent's `sql_query` use the same connection, so they see the uncommitted rows. A transaction keeps
the file locked against other writers until it ends.

The agent can read the open database with its `sql_query` tool, without asking: one statement that
SQLite confirms cannot write (SELECT, WITH, VALUES, EXPLAIN) or an introspection pragma
(`PRAGMA table_info(t)`, …), even when you enabled writable mode. Writes, transaction control and
other pragmas are refused and left to you. It runs on the same connection, so it waits while your
query runs ("busy"); your draft and results are not touched. It gets at most 500 rows (50 unless it
asks) as a Markdown table.

History keeps the statements you run (Ctrl+Enter, run all), per database file, in
`<data>/sql-history.json`: the last 500 (and 256 KiB) per database, for the 20 databases used most
recently. Statements over 16 KiB are not kept. The pane's own queries (`sql tables`, …) and the
agent's are not kept. `sql history users select` lists only statements containing every word.
Like drafts, history can hold sensitive literals; on Unix the file is readable only by you. Delete
it to clear the history. A damaged file is reported and left as it is, never overwritten.

The structure view lists, one row each as `section | name | definition`: columns (type, NOT NULL,
default, primary key position, generated), indexes (with the columns, `(expression)` for expression
terms, and whether they back a primary key or UNIQUE constraint), `references` (this table's
foreign keys, by the table they point at), `referenced by` (other tables' foreign keys to this one),
triggers, CHECK constraints, and the CREATE statement one line per row. Enter on a `references` or
`referenced by` row opens that table's structure. It is one read-only query, so Esc cancels it,
it shows in the log as `schema`, and `sql copy` copies it. Rows are not counted (that scans the
whole table): run `SELECT count(*) FROM t` for that. Text over 4,096 bytes per cell is cut, so a
very long CREATE statement ends in `…` and CHECKs after the cut are not listed.

The data view shows 200 rows at a time and fetches one more to know whether another page follows,
so `rows 1–200+` means there is more. Filters and sorts start again at the first page; the sorted
column's header shows ▲ or ▼. The filter is your own SQL, used as `WHERE (<filter>)`, and
`sql filter` takes the rest of the line exactly as typed, quotes included (`sql filter name = 'bob'`); the page
runs read-only even in writable mode, and as one statement only, so a filter cannot change the
database. The data view leaves your draft alone and stays available after other queries: `sql filter`,
`sql sort` and paging go back to it. Its pages show in the log as `view`. A table without a
primary key shows its `rowid` first (as `_rowid_` or `oid` if a column is named `rowid`), since
that is how an edited row is found again.

In writable mode a table's cells can be edited in the data view. The arrows move a cell cursor
(the selected cell is shown reversed) and Enter edits that cell: type, Backspace, Ctrl+U clears,
Enter keeps the value and Esc drops it. Text is stored as typed and the column's type converts it as an INSERT
would (`42` into an INTEGER column is the number 42); `sql null` sets NULL. Delete marks the
whole row to be deleted. `+` (or Insert) adds a new row after the page's rows, in green, its
cells showing `DEFAULT` until given a value; Delete drops it again. Changed cells show in yellow
and deleted rows struck through, also after paging, filtering or sorting. Views, and cells the result holds only in part (text over 4,096
bytes, blobs), cannot be edited; use UPDATE in the draft. A row needs its whole primary key (or
rowid) to be edited.

`sql save` (right click / `p`) lists the UPDATE, DELETE and INSERT statements (a new row sets only the
cells given a value, the others take the column's default). Review with Page Up and Page Down.
Enter alone cancels and keeps the pending edits; Tab then Enter runs them inside
`SAVEPOINT robotou_save` … `RELEASE robotou_save`. Each must change exactly one row: if one fails,
or changes no row because someone else changed or deleted it since the page loaded, everything is
rolled back to the savepoint, nothing is saved, and the edits stay in the grid. Saved, the page
reloads. In an open transaction (`sql begin`) the save becomes part of it and waits for
`sql commit`. Unsaved edits block opening another table, disconnecting and reconnecting, and
quitting asks once more; `sql discard` drops them. Save statements show in the log as `edit`.

The log strip at the bottom of the SQL pane shows the last statement sent to the database; Alt+L
opens the last 12. It lists everything run this session, with who asked for it: `you`, `schema`
(`sql tables`, `sql columns`) or `agent` (its `sql_query`), the UTC time it finished (`09:41:07Z`),
how long it took, and the rows, changes or error (in red). Rows ending in `+` were cut off. The log
keeps 1,000 entries in memory and is not saved.

Everything from the earlier SQL implementation has been ported; see
[the porting guide](milestones/m6-sql-port.md) for how the pieces fit.

Session restore keeps only the path and draft, not results, credentials, writable mode or live handles.
Restored SQL panes stay disconnected until `sql connect`, and never replay saved SQL. Old SQL
placeholder sessions automatically upgrade to the real pane. Drafts may contain sensitive literals;
treat session files accordingly.

## Personal tasks

Open `/todo` (or `todo.open`) to enable the optional built-in add-on.
It is separate from the example that scans code comments. Press n, type a
title and Enter. Optional fields use `Title | YYYY-MM-DD | priority | tags`,
for example `Book tickets | 2027-01-04 | 1 | #trip #home`. Leave a field
blank to skip it. Priority 1 is highest; 2 is the default. The date uses
the local calendar. If this build includes Calendar and both add-ons are
enabled, Calendar shows open tasks with due dates. You can add, edit and
complete them there using the same local Todo data.

With both enabled, the toolbar has a single **Calendar** button. Choose **Todo** on the view bar
to see all tasks, including those without dates. Choose **Calendar** to return.
Both views are also available from **Actions**. The original commands, data and sync settings stay available.
With Calendar disabled, Todo keeps its own button.

The desktop task list puts the title beside its priority and due date.
A red **!** indicates an overdue task. A green **✓** appears on completed tasks.
Click **□** beside a task title in the list, month grid or calendar details to complete it.
The marker beside a date summarizes that day. Click it to select the day.
Click **☑** in Done to reopen it. The **Done** and **Reopen** actions work from the keyboard.
In narrow windows, tags and notes follow the title.

Choose **More** to see available actions and views in Todo or Calendar.
Use ↑/↓, PgUp/PgDn, Home/End or the wheel to move. Enter or a click runs an action. Esc closes the menu without changing
the selection. Marked batches keep their own controls instead.

1–4 select open, today, overdue and completed. 5 shows tomorrow and 6 shows
this Monday through Sunday, including overdue tasks in that week. Click the
tabs or use their numbers. Press Ctrl+F to filter titles, tags, lists and notes,
Enter to apply (an empty filter clears it), Esc to cancel. Choose **More → Sort** to switch
between due and priority order. Filters and sorting stay in the open pane.

In **Today** and **Tomorrow**, press **n**, type a title and press **Enter**.
The new task is due on the selected day. A typed or pasted pipe-separated
task uses its own date, including an empty date. Other tabs start without a due date.

When space permits, click **Today**, **Tomorrow** or **In a week** in the
task form to set the due date without leaving the title. These dates are
relative to today on your computer. **Ctrl+S** saves and **Esc** cancels.

**Paste a list** directly in Todo or Calendar, or paste several lines in
a new form with only the date or start filled in. Use one item per line.
Blank lines are skipped. In Today and Tomorrow, plain task titles inherit
the tab's due date. In Calendar, use **More → Task** first to paste tasks due on the
selected day. A full pipe-separated task uses the date in that line.

Review the items with the wheel, ↑/↓ or PgUp/PgDn. Paste again to replace
the preview. **Ctrl+S** or **Save all** saves the whole list together.
**Esc** returns to the original list or draft. Enter alone leaves the preview
open. If any row fails, nothing is added. A batch can contain up to 100 items,
48 KiB after dates are filled in, and 2048 bytes per item.

- **More → Details** opens task details. Enter a list name or choose an existing one with F2,
  then Tab to add a one-line note. Clear the name to leave the list. Use **More → Group**
  to group by list and show subtasks immediately after their parent.
- **More → Subtask** creates a subtask of the selected top-level task. Subtasks inherit the
  parent's list, have their own due date, note and completion status, and
  remain searchable even if the parent isn't in the view. Remove subtasks
  before deleting a parent; there is no cascading delete.
- Press Space or click the first column just left of a checkbox to start a batch.
  While marks are active, checkboxes change the selection. Ctrl+A selects or clears all
  tasks in the current filtered view, including rows off screen. **Done** completes the selection. **Reopen** restores completed tasks. Esc clears marks without
  saving. If another session changed a selected task, the entire batch
  rolls back. Esc then F5 reloads the list.
  After a successful change, click the [count in the header](architecture/desktop-todo-completed.png)
  or press **4** for Done or **1** for Open to see the destination list.
- **More → Timing** opens timing for an open task. Use Tab, F2 or clicks to set the date,
  local time, repeat rule and optional alert (0–1439 minutes before the
  deadline). Date-only tasks become overdue the next day. Clearing the
  date also clears the due time, recurrence and relative alert.
- For a one-time reminder independent of the deadline, type
  `@2027-05-10 09:00` in **Reminder**. A task can have a reminder without a
  due date. The editor shows the saved time with its UTC offset. When a
  local time repeats, include the offset, e.g. `@2027-11-07 01:30 -05:00`.
  Changing the deadline leaves a fixed reminder and its snooze alone.
  Use F2 and **No reminder** to remove it, or choose a number of minutes
  to replace it with a relative alert. Press Esc to discard the edit.
- Completing a repeating task creates one next occurrence based on its
  due date, not the completion date. Daily, weekly, monthly and yearly
  rules skip absent dates (Jan 31 → Mar 31). The new task inherits priority,
  tags, list, note, parent, time and relative alert. Fixed reminders and
  child tasks stay with the original occurrence. Reopening and
  completing the old occurrence cannot create a second copy.
- 7 shows delivered and snoozed reminders. Use **More → Snooze** to choose a delay or
  dismiss this occurrence, then Enter to save. Snoozing does not change
  the deadline. Use F5 to refresh an already open view. A reminder missed
  while offline is delivered once on the next poll with Todo enabled.
  The global notification contains a count, not private task titles.
  Calendar does not need to be enabled.

Use ↑/↓ or the wheel to select a task, **Done** or **Reopen** to toggle completion, Enter or a
double click to edit, Delete then y to delete, Esc to cancel, F5 to reload.
New and existing tasks open on the title. Click Due date or Priority, or press
F2 in that field, to pick a value. Task list names and tags suggest matches
as you type. Ctrl+Space shows matches on demand. Tab takes the highlighted
value. The Tags picker reuses up to 64 tag sets from the current list.
Use F2 for the full picker, including Clear. Apply/Enter returns
to the draft; save with Enter. You can still paste a complete pipe-separated task.
If another session edits or deletes the task, saving a stale edit does not
overwrite it. F4 prepares a new draft with just the four task fields above,
not notes, lists, parent links, repetition or reminders. Review and press
Enter to insert the copy, or Esc to discard. This also applies to task edits
in Calendar. The profile's `todo/local.sqlite3` is local and not encrypted. Disable in
Settings → Add-ons without deleting data.

## 2FA codes (OTP box)

OTP is a trusted bundled add-on, enabled by default. Switching it off in Settings
closes the OTP box immediately without deleting the vault or locking Mail. Re-enabling it
requires OTP authentication again. For manual edits, set `enabled = false` in
`[addons.otp]` and restart. Enabling it from the launcher takes effect immediately. The live OTP box follows workspace
switches; unlocked codes and passphrases are not saved in session files.

The **⚷ OTP** launcher of the second toolbar (or `otp` in the palette) opens a box with two-factor codes: TOTP (SHA1, SHA256 or
SHA512, 6 to 10 digits, any period), counter-based HOTP and Steam Guard codes.

They are kept in one encrypted file, `<data dir>/otp/codes.json`, readable only by you. The
first visit asks for a passphrase (at least 8 characters, typed twice); it cannot be recovered.
The same passphrase opens the mail vault. A manual OTP lock still requires separate OTP authentication. Unlocking
takes about a second: the key is derived with Argon2id (256 MiB).

On the desktop, the first screen shows the two setup steps. Press Enter or click Continue
and then Create vault. At step two, Esc or Back clears both fields and returns to step one.
With an empty vault, use ↑/↓ or Tab/Shift+Tab to select an action, then Enter, or click its row.
The direct keys are n for a URI, s for scanning, i for importing and Shift+L for locking.
Once the list has entries, Tab and Shift+Tab switch groups as before. Locking replaces the list
with a masked input. The desktop lock screen omits the local path.

**Remembered passphrase.** Once typed, the passphrase is remembered in the system's credential
store (Windows Credential Manager; on Linux the Secret Service: GNOME Keyring, KWallet), and
the 2FA tab and the mail panel open by themselves when you show them, in this run and the next ones.
Neither pane locks on inactivity. In OTP, **L** or `otp lock` prompts for the passphrase
on the next OTP unlock and keeps Mail running. An explicit **Lock Mail and OTP** or
`mail lock` revokes the shared session. `vault forget` removes it from the store; `[vault] remember = false` in
`config.toml` stops robotou from remembering it. Where there is no credential store (a Linux
box without a desktop session, say), the passphrase is asked once per run as before. Anyone
who can use your login session can open the vaults; the passphrase still protects copies of
the files elsewhere.

**Export selected codes.** Tick rows, Ctrl-click individual codes or Shift-click a range.
Space toggles a code, Shift+↑/↓ extends a range, Ctrl+A selects the visible list and Esc clears it.
Right-click a selected row or press Shift+F10 and choose **Export selected codes**.
Review the count, then click **Export** or press Enter. Esc cancels.
The encrypted JSON in `<data dir>/otp/exports/` includes the selected secrets, groups,
notes and HOTP counters. Use the original vault passphrase to import it on the new client.

The file is an Ente Auth encrypted export (Argon2id and XChaCha20-Poly1305), so Ente Auth
imports it with the same passphrase (import, choosing an Ente Auth encrypted export).

| Key | Action |
| --- | --- |
| ↑↓, PgUp/PgDn | Choose |
| Ctrl+C or double-click an entry | Copy the current code without spaces. Single-click selects the row. HOTP counters stay unchanged. |
| Toolbar → Edit groups | Edit the selected entry's groups |
| Tab / Shift+Tab | Move among group filters |
| F2 on a named group or right-click its sidebar row | Set an icon or short label. Ctrl+S saves. Esc cancels. |
| Toolbar → Note / Edit note | View / edit the selected entry's password-gated note |
| Ctrl+F | Filter by name or group (Esc clears) |
| n | Add one `otpauth://` URI (paste it) |
| Toolbar → Scan QR | Select one OTP QR code on the local screen |
| Toolbar → Import | Import a file |
| Delete | Delete, after `y` |
| Toolbar → Next (HOTP) | Next code of a counter (HOTP) entry |
| `L` | Lock |

On the desktop, choose **OTP** after selecting a screenshot, or use **OTP from clipboard image**
(`otp clipboard`) or **OTP from screenshot file** (`otp image`). Images are decoded locally.
If locked, unlock within 60 seconds. Check the account before confirming the import.

**Scan a QR code.** Unlock OTP and choose **Toolbar → Scan QR**, then drag around one visible QR code,
including its white border. Check the account label: `y` adds that code, `n` skips it,
and Esc stops without adding the remaining entries. Each accepted entry is saved
immediately. For Google Authenticator migration codes, press Enter between entries to
review the next account. Select each QR separately. Other URLs are not opened. Duplicate entries are not added.

Screen capture runs locally, not on a remote workspace. The selection expires after
45 seconds. robotou does not copy the image to the clipboard, save it or upload it.
Windows uses the built-in Windows PowerShell and Windows Forms. Linux needs
`/usr/bin/maim` for X11 or `/usr/bin/slurp` and `/usr/bin/grim` on a compatible
Wayland compositor. For an SSH terminal, an unsupported compositor or blocked
desktop permissions, use **n** to paste a setup URI instead.

A group badge can use an emoji or up to eight display columns of text. Leave the field empty to reset it.
Badges are stored with the encrypted entries. Editing a badge keeps the original name and memberships.

The selected-entry action row always shows **Edit groups (t)** and can be clicked, so group editing
does not depend on the bottom hint bar. The editor keeps the entry's existing groups as structured
values (including group names that contain commas). Space or Enter toggles an available group;
`[-]` removes a current membership. In **New groups**, commas or fullwidth commas separate new
names and a leading `#` is ignored; Enter adds them to the candidate list but does not save. Tab and
Shift+Tab stay within the form. Use the visible **Save** action or Ctrl+S to persist, and **Cancel** or
Esc to leave; changed candidates require explicit discard confirmation. An empty membership is
valid and places the entry in **Untagged**. Editing groups never reveals a note or asks for another
passphrase after the vault is already unlocked.

**Toolbar → Import** imports either of Ente Auth's exports (its data export, encrypted or plain): the encrypted one
asks for its export password, the plain text one is a list of `otpauth://` URIs, which most
other authenticator apps export too. Tab completes the file's path as a shell does (`~` is your
home folder; several matches are listed). Codes already in the vault are skipped, and lines that
are not codes are counted and named. Delete a plain export once imported: it holds every
secret unencrypted.

## Mail

Mail is a bundled add-on. On a new profile it starts off: opening it asks whether to enable it, or
turn it on under Settings → Add-ons. Profiles that existed before add-ons keep Mail on. Turning Mail
off saves the choice and takes effect after robotou restarts; from then on no Mail pane, listener or
background work starts until you turn it on again. Accounts and saved mail are kept either way.

On the desktop, follow the two steps to create a vault. Mail and OTP share
a passphrase. Click **Add a mail account** in the empty account list or
press **A**. Select a field with a click or Tab, then choose a password or
Microsoft sign-in. **Ctrl+S** checks the form and focuses the first invalid
field. **Esc** closes suggestions first, then cancels setup. The form stays
visible even on narrow terminals. F6 resumes after account setup.

The **Mail box** reads and sends mail over IMAP and SMTP: **✉ Mail** in the second toolbar, Alt+7 in the
JetBrains keys, View → Mail box, or `mail` / `tab mail` in the palette. It opens over the screen
with **the mail panel** on the left: your accounts and their folders. Enter on a folder shows it
in the **mail pane** beside the panel.

In a wide window, the list stays beside the reader or composer. While you read, an empty
Mail Agent folds into one line. Click that line or press Ctrl+J to type. A conversation,
unsent input, a draft or a pending approval keeps the panel open. Ctrl+G hides or restores it.

F6 moves between the list, content and Mail Agent. On small screens you see one region at a time.
With a message open and at least 28 columns and 14 rows in the pane, you can also click the tabs
above it. Returning to the reader restores your position. Resizing keeps the message and draft.
Esc clears a search or selection in the list before returning to the open message.
Folder and move selectors switch to the content region in compact mode, keep the current choice
highlighted, and scroll to choices beyond the first screen. Status, errors and destructive questions
stay visible in the message-list region even when hints are off; an unseen question is never acted on.
A dirty composer is not replaced by choosing another message, folder, account or Agent draft: save
or explicitly discard it first.
`focus left` and `focus right` move between the panel and the pane; closing the pane leaves the
panel, and the launcher again (or a click around the box) closes the box. The pane and its folder
are kept with the session; an older session's mail tab or panel opens in the box. Like the `otp` tab, mail belongs to you, not to a workspace: it is the same in a local
and a remote workspace, and it connects from the machine robotou runs on.

| In the panel | Action |
| --- | --- |
| ↑↓, Enter | Choose; open the folder (Enter on an account folds it) |
| →, ← | Unfold, fold (← on a folder goes to its account) |
| n | Write a new message from this account |
| `A`, `X` | Add an account (in the mail pane), remove this one (after `y`) |
| F5 | Refresh the folders |
| `L` | Lock |

Accounts and their passwords or tokens are kept in one encrypted file,
`<data dir>/mail/accounts.json`, readable only by you, in the same format as the 2FA vault and
opened with the same passphrase (see [Remembered passphrase](#2fa-codes-otp-tab): it opens by
itself once remembered). The first visit, when neither vault exists yet, asks for it (at least
8 characters, typed twice); it cannot be recovered. Mail stays available during inactivity and when you manually lock OTP.
The explicit shared lock remains available in Mail.

**Message menus.** Right-click a message or press Shift+F10 in the list or reader.
The menu follows the focused region, even when the list and reader show different messages.
Use **More actions** or → for categories, spam controls and other commands.
Click **Back to menu**, press ← or press Esc to go back. Esc again closes the menu.

- A single row offers reply, forward, read status, star, move and delete.
- Marked rows offer group actions. Check the number shown before confirming deletion.
- The reader offers **Reply All** and **Export** directly. HTML messages also
  offer **Preview in workspace** on the desktop. Press `h` to toggle plain text.

**Export messages.** Choose **More actions → Export** for an unmarked row.
In the reader or a marked selection, choose **Export** on the first page.
One message produces the original EML. A group produces one MBOX with attachments.
Files are saved unencrypted in `<data dir>/mail/exports/`.

### Contacts

Mail keeps an encrypted address book for each account in a
`.contacts` file beside the mail vault. Type part of a name or address in **To**, **Cc**
or **Bcc**. Use Up/Down and Enter or click a match. Escape closes the suggestions.
Only the current recipient is replaced. Check the full address, especially for matches
marked **From headers**. A sender can choose any display name.

Learning is on by default. It uses From, Reply-To, To and Cc from synchronized or
opened messages outside junk, trash and draft folders, plus To and Cc after SMTP
acceptance. It skips Bcc and message bodies. Locking clears the suggestions.
Press **K** in the message list to pause learning,
save a name, pin, block or forget an address. Blocking hides suggestions without
filtering incoming mail. Clearing learned addresses keeps saved, pinned and blocked
entries. Forgotten addresses stay suppressed until saved manually. Each account holds
up to 10,000 learned contacts and 10,000 protected entries.

### Adding an account

`A` (or `+ add account` in the panel) opens the account form in the mail pane. Type the address: for Outlook.com/Hotmail, iCloud, Yahoo,
Fastmail, QQ, 163/126/yeah.net and Aliyun the servers are filled in, and the form says what to
sign in with; for other domains it guesses `imap.<domain>` (TLS, 993) and `smtp.<domain>`
(TLS, 465), which you can change. Tab and Shift+Tab move between fields, ←→ change a choice,
`Ctrl+S` adds the account.

- **Password**: your password, or the app password or authorization code most providers want
  for IMAP (iCloud, Yahoo, QQ, 163 and others: see their security settings).
- **Microsoft** (Outlook.com, Hotmail, Microsoft 365): Microsoft no longer accepts passwords
  for IMAP and SMTP, so robotou signs in through your browser (OAuth2). Leave *Client ID* empty
  to use Thunderbird's public client ID: Microsoft's sign-in page then names Mozilla
  Thunderbird, and a Microsoft 365 organisation may need its admin to allow Thunderbird.
  Mozilla can change or restrict that ID, so for your own you can register an app: in the
  Azure portal, *App registrations*, new registration, accounts in any organizational
  directory and personal Microsoft accounts; add a *Mobile and desktop applications* platform
  with the redirect URI `http://localhost`; under *API permissions* add `IMAP.AccessAsUser.All`
  and `SMTP.Send` (Office 365 Exchange Online) and `offline_access`.

New Gmail accounts (`gmail.com` and `googlemail.com`) are not supported. The Microsoft
client ID cannot be used for Google. Existing accounts are not removed, and you can still
send messages to Gmail addresses.

The browser sign-in comes back to a port on this machine, so it works where robotou runs on
your own computer. When it cannot come back (robotou over SSH, or the browser ends on a page
that does not load), copy that page's address from the browser, paste it into the tab and
press Enter: the code in it finishes the sign-in. `Tab` copies the sign-in address, to open
it in a browser yourself. The refresh token is kept in the vault; access tokens are renewed
as needed.

TLS uses the same certificate roots as robotou's web requests and always checks the server's
certificate. An unencrypted connection is only allowed to this machine (a local bridge).

The panel's title row has two buttons: `✎` writes a message from the selected account (as `n`)
and `⟳` reads the folders again (as F5); they are dimmed while the vault is locked.

After a successful Microsoft mailbox sign-in, choose **Set up Outlook Calendar sync**.
Existing accounts can open **Toolbar → Set up Outlook Calendar sync** in Mail or Calendar.
Review the account and grant Calendar permission separately. If a calendar is already
linked, check it before syncing. Use **S Settings** to enable Calendar and the periodic
timer in Automatic sync.

### Reading and writing

In the mail pane:

| Key | Action |
| --- | --- |
| F6 | Focus the message list, reader/composer, or Mail Agent in turn |
| Ctrl+J | Focus the visible Mail Agent from the list or reader |
| Ctrl+G | Hide or show Mail Agent |
| Ctrl+U in Mail Agent | Clear the unsent input |
| Esc in Mail Agent | Reject a pending action, cancel work, or return to the content when idle |
| ↑↓, PgUp/PgDn | Choose in the focused list; this does not open or mark the message read |
| Space; Shift+↑/↓; Ctrl+A; Esc | Mark/unmark and move down; extend; mark all shown; clear |
| Ctrl+click; Shift+click; click | Toggle; mark a range; clear marks |
| Enter | Read (marks it read) |
| n | Write a new message |
| `h` in the desktop reader | Switch between HTML and plain text |
| `o` in the desktop reader | Open HTML in a workspace tab |
| Toolbar → Reply / Reply All | Reply, reply to all (without your own address) |
| Toolbar → Forward message | Forward |
| Delete twice | Review and confirm. The second press can also be `y`. Esc cancels |
| Toolbar → Bayesian categories | Open Bayesian categories for the current message |
| Toolbar → Move | Move to another folder, after `y` |
| Toolbar → Spam / Not spam | Preview Spam or Not spam from the list or reader. Press `y` to confirm |
| `F`, then `J` | Select an existing folder and confirm its use as Junk for this account |
| `U` in the reader | Preview a mailto unsubscribe draft |
| Toolbar → Mark read / unread | Read / unread |
| Toolbar → Add star / Remove star | Star |
| F5 | Refresh |
| `M` | Load or retry up to 50 older messages in the current folder |
| Ctrl+F | Search the live folder on the server |
| Toolbar → Offline mail | From the list, open read-only offline mail for this account |
| `P` | While reading, keep this message including attachments offline |
| `U` | From the list, open local recovery drafts for this account |
| `F3` | While composing, open templates for the sending account |
| `F4` | While composing, save a local recovery copy |
| `F7` | While composing, preview and confirm a scheduled time |
| `F8` | While composing, confirm immediate sending with `y` |
| `z` | Cancel a queued message in the composer or Outbox |
| `B` | From the list, open Outbox for this account |
| `N` | From the list, edit desktop quiet hours |
| `F` | Show another folder |
| Tab, Shift+Tab | Next, previous account |

Marked messages have `✓` and are counted in the tab title. Delete, move and read/unread act on
all marks; delete and move ask once and name the count. The server receives one UID set per
folder rather than one request per message. Marks follow the folder's UIDVALIDITY and message UID
through refreshes; rows that are gone lose their marks. A changed marked group is never used by
an older question. A delete asked from an already-open reader remains bound to that reader's
original account, folder, UIDVALIDITY and UID even if the list switches accounts; the question names
the account and does nothing if that account has disappeared. Successful messages lose their marks,
failures keep them, and the result says how many were and were not done. With no marks every existing
action still targets the selected message.

**History (terminal).** Use Down, Page Down, End, the wheel or the scrollbar
near the bottom to request the next page. Each request starts below the last
UID, not at the newest message. Gaps in UIDs and a removed boundary message
are supported. Reading a page does not mark messages read. The server must
supply UIDVALIDITY; a reset discards the old cursor. A failed page waits for
`M` to retry. This does not expand search results or the offline cache.

**Shared account connection.** In one robotou process, the panel, reader,
and Mail Agent share one worker for the same vault path, unlock generation
and account settings. Each client receives its own replies. Closing a client
or locking the vault cancels its queued work before dispatch, not operations
already sent. Separate robotou processes are not coordinated by this worker.

**Background refresh.** After the first page, the account worker can check
just the current page's UIDs, sizes and flags. It fetches headers and previews
for new or changed rows, not unchanged messages. A different folder, reset
UIDVALIDITY or unreliable response forces a fresh list. Manual `g` always
requests a fresh list.

**Live Inbox.** In Settings → Automatic sync enable both automatic sync and
Mail. The active workspace uses one signed-in IMAP connection per account.

- **IDLE** checks the newest 50 Inbox messages after a server change.
  A command interrupts the wait. **Reconnecting to Inbox…** indicates a
  broken connection. The worker retries after about four seconds, then
  increases the delay to about a minute. Authentication failures wait for
  scheduled checks or user actions. Locking the vault, leaving the active
  workspace or disabling automatic sync stops the watch and its retries.
- **Scheduled checks** indicates a server without usable IDLE. Scheduled
  Inbox checks continue during searches and editing. At most once per
  minute, a scheduled check can also check one other folder in rotation
  among the first 128 listed mail folders outside Inbox. Counts reflect
  the last successful check. Without a `[sync]` section, the legacy timer
  remains available.
- The Mail badge counts each Inbox once. Other folders
  show their own counts. A partial page uses `STATUS UNSEEN` only if the
  mailbox generation and size match. A complete page can use the returned
  flags. An unknown count hides the aggregate badge until it is known.
- With offline caching enabled, updated pages, their highest observed UID
  and last checked count are saved in the encrypted catalog even when the
  terminal is not drawing. A new unlock starts with a silent baseline.
- A terminal notification reports only the number of newly observed unread
  messages. Each account starts silently on unlock and after a UIDVALIDITY
  reset. Loading older pages or marking old mail unread doesn't notify.
  A large burst may exceed the checked page; notifications are not a delivery
  log. A push won't replace search results. When the refreshed page overlaps
  the loaded list, older pages and the selected UID are retained. If the
  pages no longer overlap, loading restarts at the newest page to avoid gaps.
- The Mail launcher shows the total unread count across inboxes.
  It shows `99+` above 99 and hides the count on lock or when a count is
  unknown. The terminal Mail title and individual inboxes show exact counts.
- **Desktop mail notifications** are off by default. Under **Settings →
  Automatic sync**, enable automatic sync, Mail and desktop mail notifications.
  Alerts say “New mail received” and omit message and account details.
  Windows sharing an unlocked vault in one process send at most one desktop
  alert per ten seconds. The first sync after unlocking is silent.
- Press `N` in the terminal Mail list to set quiet hours in local time.
  Enter a range such as `22:00-07:00` and press Enter. Save an empty field to
  turn quiet hours off. The range is encrypted beside the mail vault.
  Terminal alerts and unread counts remain available during quiet hours.
- Linux uses `/usr/bin/notify-send`, Windows uses a temporary notification
  area icon, and macOS uses `/usr/bin/osascript`. Where supported on Linux
  and Windows, clicking opens terminal Mail without reading a message.
  Over SSH or if delivery fails, robotou keeps terminal alerts. Locking
  cancels pending actions and requests dismissal where supported. The OS
  may retain a notification or silently suppress it.

**Offline mail.** Choose **Toolbar → Offline mail** in the message list and confirm with `y` to enable
caching for this account. After unlocking, a recent snapshot can appear while
the live list refreshes. Cached rows show the last sync time and can be stale.
Offline reading leaves server flags unchanged and never queues actions.

- With caching enabled, synchronized pages and text from opened messages are
  saved automatically. For a complete message, choose **Keep offline** in the
  live reader or press `P` in the terminal. Refresh the folder first if the
  message is missing from the cache. Complete messages can be up to 12 MiB
  each, including MIME encoding. Cached attachment downloads create ordinary
  files outside the encrypted cache. In the terminal, choose `1`–`9` and a new path.
- Press Ctrl+F to search cached mail. Use `Tab` to
  cycle between this account, its current folder and all cached accounts.
  Use `!`, `*` and
  `@` to filter unread, starred and attachment-bearing messages.
- Results show 50 matches per page, newest first. Use `[` and `]` or the
  previous and next buttons. If a refresh changes the cache between pages,
  press F5 or choose **Reload** to restart with the same filters.
- Searches cover cached subjects, senders, previews and downloaded text,
  including recipients saved with that text. The counts show cached headers,
  last known totals for those folders and available text bodies. A preview
  can match even if the full body is missing. Attachment contents and
  server-only mail are outside this search.
- The index shares the encrypted catalog. Old caches are searchable before
  their next update. If space runs short, the app drops index data before
  evicting messages and checks the remaining text directly.
- The cache holds up to 200 rows per folder across 12 recent folders.
  The text limit is 256 KiB per body. The encrypted catalog uses a 4 MiB
  serialized budget. The profile reserves 6 MiB for the sealed catalog
  within a 512 MiB total cache budget. Old copies can be evicted.
- **Clear cache** or `D` then `y` clears this account's snapshots and disables
  caching. Contacts and local drafts are separate. The disposable `.offline`
  catalog and `.offline.parts` files sit beside the vault.

**Templates.** In the composer, choose **Templates** or press `F3`.
Use Ctrl+S in the terminal template list to save the subject and body under a new name. Templates are encrypted per
account. They contain no address fields or attachments. Review any quoted
text before saving.

Select a template to preview it. **Append** (`a`) keeps an existing subject
and adds the text at the end. **Replace** (`r`) replaces the subject and body.
Both leave recipients and attachments alone. The only substitutions are
`{{name}}` for the first To recipient’s display name and `{{date}}` for the
local date in YYYY-MM-DD format. A missing name stays visible as `{{name}}`.

**Bayesian categories.** Click **▾ Bayesian categories** in the reader.
It applies to the displayed message. Right-click a message
or choose **Toolbar → Bayesian categories** for the full training and rule controls. Click Work, Personal, Travel or a previous category
to label the message. Click another category to correct it. **Forget this label** undoes
the manual label. **New category** lets you type your own name and click **Label this message**.
Only manual labels train this account.

In Bayesian categories, check the destination and click **Confirm and move** or press **m**.
Mail uses the first matching active category move rule, falling back to the category name.
It creates a missing folder and moves only the displayed message. If the move fails, the label remains.

Try labeling an invoice **Finance** and a booking confirmation **Travel**.
After examples in at least two categories, open a different message. Mail
suggests at most one category and shows the words or sender that helped.
It leaves uncertain messages for you to classify. Add representative examples
in each category to improve the suggestions.

| Task | Action |
| --- | --- |
| Create a category and label the message | `n`, enter a name, Enter |
| Confirm a suggestion or correct a label | ↑ or ↓, Enter |
| Remove the current training example | `u` |
| Delete one category | Click **×** by the category, check the sample count and confirm |
| Clear all examples for this account | In the full panel, Delete, then `y` |

Only your explicit labels train the local model. Each message has one
label. Changing it replaces the old example. Byte-identical copies in this
account count once. Categories disappear when their last example is removed.
Deleting a category removes its examples from the current account and keeps the messages and saved rules. Preset names remain available as shortcuts. Clearing training keeps saved preview rules. Spam actions do not train this model.

**Preview rules.** In local categories, press `r` or use **Rule preview for
this message**. For example, choose **Category**, enter **Finance** and
select **Would star**. In the terminal use Tab to switch fields and the
arrow keys to change options. Press Enter or click **Test rule**.

Each rule can have up to eight conditions. For example, combine **Category**
equal to **Finance** with **Has an attachment**. **Match all conditions**
requires both. **Match any condition** accepts either. If missing data
could change the result, the preview shows **Insufficient data**.

| Task | Action |
| --- | --- |
| Add or remove a condition | F3 or F4 in the editor |
| Switch between all and any | F5 |
| Save a tested rule locally | Ctrl+S |
| Edit a saved rule | `p`, select a rule, Enter |
| Pause or resume a preview | Space on the selected rule |
| Reorder or remove a rule | `m` or Delete |

Rules run in display order. **Stop on match** skips later previews.
Paused rules have no effect. Editing a rule keeps its position and pause
state. Test the new version, then press Ctrl+S or click **Replace preview**
to save it. A preview never changes flags, moves messages, creates folders
or sends mail. Folder names in move previews are hypothetical.

Your label takes precedence over any suggestion. Category and folder use
exact matches. Addresses, subject, list ID and body use literal substring
matches. Comparisons ignore case. Attachment checks use the reader’s MIME
attachment list. Size compares the full message in bytes, including headers
and encoded attachments. An exact size meets neither strict inequality.

Read, starred and replied conditions use the last flags observed for that
message in the current account and folder. Missing flags stay unknown. A
batch captures the flags at selection time. To refresh them, reload the
message list, remove the message from the batch and add it again.

**Evaluate suggestions.** Press `e` in local categories or click **Evaluate
and preview batch**. You can do this with an empty test batch. Mail hides
one label at a time and predicts it from the remaining examples. It skips
categories with only one example and needs at least two categories.

- **Suggestion accuracy** is the share of suggestions that matched your labels.
- **Suggestion coverage** is the share of eligible examples that got a suggestion.
- A dash means the denominator is zero. Check the counts for each category.
  A few examples can give a misleading estimate of performance on new mail.

**Try several messages.** Open each message and press `C`, then `b`. Select up to 20 messages per
account. Press `e` or click **Evaluate and preview batch** to see the
category, each rule’s decision and the match totals. Use ↑ and ↓ to scroll
in the terminal. The preview uses the latest saved rules and your current
labels. Adding messages to the batch does not train the model.

To compare an unsaved change, select messages first, then test a new or
edited rule. Press `e` or click **Compare on test batch**. The arrow shows
the saved result followed by the proposed result, including changes to
later rules. A dash on the left indicates a new rule. In the terminal,
Esc returns to the tested rule so you can save, adjust or discard it.

Press `b` again to remove a message or `B` to clear the batch. Selected fields stay
encrypted in memory for this unlocked session. Identical copies in the
same folder count once. Copies in different folders can test folder rules
separately while sharing a label. The report never fetches or changes mail.

The per-account multinomial naive Bayes model uses sender address and
domain, subject and the first eligible text body. It uses words and individual
or paired CJK characters. The body must fit within 16 KiB. Mail stores
hashed features, message fingerprints, labels and preview rules encrypted
alongside the vault. Each account supports 24 categories, 1,024 examples
and 24 saved previews. There is no background mailbox scan.

### Automatic rules for new Inbox mail

All rules start off. Test a rule and save its preview first. Enabling it
can change real mail, including messages classified by a suggestion.
Check the account, conditions and destination before you confirm.

| Task | Action |
| --- | --- |
| Enable one rule | Open a message, press `C`, `p`, select it, press `a`, then `y` |
| Turn off one rule | Select the enabled rule and press `a` |
| Stop all rules for the account | `A` in the category or rule list |
| Check recent results | `h` in the rule list |

Enabling or disabling a rule resets the starting point. The next Inbox
sync establishes a baseline and leaves the existing mail alone. Later
syncs consider up to the ten newest arrivals on the page, at most 1 MiB
each. Unseen arrivals outside that window and larger messages are skipped.
Mail uses a read-only fetch for the complete message and checks its UID
and folder generation. History, searches and other folders never run rules.

Only enabled rules run, in display order. The preview includes all saved
rules, so a preview-only rule with **Stop on match** cannot block an enabled
rule during a live sync. Matching uses the original message and flags.
A rule can add a star, mark read or unread, or move to an existing folder.
A move ends processing. Enter the exact displayed folder name. Mail requires
a unique destination and native IMAP MOVE support. It refuses Inbox and
folders identified as Junk, Trash, Drafts or Sent. It remembers the last
256 move attempts by message content to prevent repeated moves of copies.

The account worker shares one set of permissions across its clients.
Locking, ending the account session, changing the Inbox UID validity,
editing rules or changing training turns automatic processing off. Stopping
does not undo a command already sent. No permissions are restored at restart.

The encrypted profile keeps the last 32 action results with time, mailbox
generation, UID, rule version, position and action. Mail records an unknown
result before sending a command. A failure, uncertain result or unavailable
move destination stops automatic processing. Check the mailbox before
enabling again. Mail never retries an uncertain action automatically.

| Capability | Availability |
| --- | --- |
| Local classification, training and preview | Available with the account unlocked and a readable message |
| Automatic actions | Explicit per-rule consent in this session only |
| Move without native server support | Skipped, with no copy or delete fallback |
| Uncertain delivery or rule outcome | Check the server before taking further action |
| Automatic forwarding and server-side Sieve | Unavailable |
| OpenPGP and S/MIME message signing or encryption | Unavailable |

### Other mail actions

**Spam and Not spam.** Select messages in one account and folder, or open a
message. Check the destination before confirming. Spam moves mail to Junk.
Not spam returns mail from Junk to Inbox. Mail prefers a unique server
Junk designation. If it is missing or ambiguous, choose the folder yourself.
The mapping is encrypted separately for each account. No folder is created.

Mail updates `$Junk` and `$NotJunk` where supported. A server can refuse
keywords and still move messages. This does not guarantee classifier training.
Mail requires MOVE or UIDPLUS to avoid expunging unrelated messages. If a
reply is lost, check both folders before acting again. Mail Agent can propose
a move with spam handling and waits for approval.

**Unsubscribe by email.** Press `U` in the reader. Check the mailto recipient.
Use the arrows in the terminal to review alternatives. Confirm to open an
editable draft. Review and send it separately through the normal outbox.
Sending reveals your email address to the recipient. Spam actions never
request an unsubscribe. Opening the message never activates a list link.

Mail accepts one recipient per alternative and only subject and body fields.
Unsupported links and unsafe fields are skipped. Mail remembers up to 256
recent draft requests in encrypted storage and warns on repeat requests.
A draft request does not prove delivery or removal from the list.

**One-click unsubscribe.** Without [trusted provider evidence](mail-unsubscribe.md),
use the email draft when available or manage subscriptions on the official site.
Mail does not verify DKIM itself. A message claiming `dkim=pass` cannot enable HTTPS.

Press `U` in the reader. If Mail also offers a draft, press `h` to review HTTPS.
Use Page Up and Page Down to read long details on a small terminal.
Check the account and host.
Press `y` or choose **Send HTTPS request** to send once. Use Esc to cancel.
The request can identify your subscription to that host.

An accepted request does not guarantee removal. If the result is unknown,
check with the list. Mail never retries automatically or follows redirects.

**Calendar invitations.** Open the message and press `I` in the terminal.
Opening the invitation never answers,
adds an event, starts an alarm or follows a calendar link. All-day end dates
are exclusive. An event ending on Friday includes Thursday as its last day.

Check the organizer and whether your answer covers the entire series or
only the occurrence shown. Choose the sending account and your attendee
address. Only confirm an alias if that address belongs to you. The organizer
will see both the selected account and the attendee address.

| Key | Action |
| --- | --- |
| `Tab` and `]` | Choose **Reply from** and **Attendee** |
| `b` if the addresses differ | **Use this attendee as my alias** |
| `a`, `t` or `d` | **Accept invitation**, **Tentative** or **Decline invitation** |
| `y` after reviewing, Esc to cancel | **Queue response** or **Cancel** |

The reply goes only to the organizer via the selected account's outbox.
Use the normal undo window to cancel. Check the outbox for delivery and
Sent-copy status. If delivery is uncertain, check Sent and the organizer
before taking further action. Mail never automatically resends the response.

Reopen the invitation to see the last response or explicitly choose a new one.
For [unsupported invitations](mail-invitations.md), export the original
message with `v` or **Export** and open it in a trusted calendar client.

**Undo send.** **Send** or Ctrl+Enter starts a 10-second undo window by
default. Press `z` during the countdown. Cancellation returns you to an
editable draft. **Send now** (`F8`) asks before skipping the delay.
Once sending starts, cancellation is unavailable.

Open **Offline mail → Outbox** or press `B` in the terminal list. Set the
delay for this account to 0–30 seconds (`t` in the terminal). A zero delay
permits immediate dispatch. Mail Agent shows the delay before approval.
Use Outbox to cancel an approved message while it waits.

Before the timer starts, robotou encrypts the exact message, envelope and
attachment contents. Changes to source files cannot change a queued message.
The outbox holds up to 128 entries and 80 MiB of encrypted data per profile.
Each submission allows up to 2 MiB of body text and 12 MiB of attachments.
If the record cannot be saved, sending stops. Delete old canceled or
rejected entries to free space.

A lock or restart interrupts waiting jobs. Review them in
Outbox and use **Recover as new** (Enter in the terminal) to edit.
If dispatch started and the result is unknown, check Sent before sending
again. Robotou never automatically retries. A failed or unconfirmed Sent
copy is reported separately from accepted delivery.

**Scheduled mail.** Press `F7` in the composer. To set the time,
type `YYYY-MM-DD HH:MM Asia/Tokyo` and press Enter. The zone is optional.
Check the displayed date and UTC offset before confirming with `y`.
If the clock repeats a minute, choose occurrence `1` or `2` to confirm.
A skipped minute cannot be scheduled. Changing time zones later leaves the
confirmed instant unchanged.

Mail sends automatically only while robotou is running, Mail is enabled
and the vault is unlocked. It installs no background service and never
wakes the computer. If you miss the time, the message stays encrypted.
On unlock, open **Outbox** to review. A clock jump, sleep, busy worker
or connection failure can also require review. Check **Sent** first if
delivery is unknown. Mail never retries an uncertain send automatically.

| Outbox key | Action |
| --- | --- |
| `s` | Confirm sending now without an undo period |
| `r` | Choose and confirm another time |
| `z` | Cancel the schedule |
| Enter | Cancel the schedule and edit a new draft that requires fresh approval |
| `e` | Export mail with a missing or changed sender to a new plaintext `.eml` file |
| `F2` | Switch the schedule and Outbox labels between Japanese and the host language |

If every account
has been removed, use `B` in the unlocked terminal to export or cancel.
The export omits Bcc addresses. Export before canceling.

**Local draft recovery.** The composer periodically saves changes on this
device. Press `F4` before locking. Check the local
save status. Each recovery copy includes To, Cc, Bcc, the message and attachment
contents. The encrypted `.recovery` archive accepts up to 64 drafts per profile,
48 MiB sealed in total, 2 MiB of body text and 12 MiB of attachments per draft.
A failed write leaves the last completed revision available.

Press `U` in the message list to open **Local drafts**.
Recovering creates a new unsent message. Check mailbox Drafts and Sent before
sending or saving again. Acknowledged submission or explicit discard
removes the matching recovery copy. A stale editor cannot overwrite a newer
local revision. Keep a separate backup before moving the profile or changing
vault keys. File sizes and write times remain visible.

Each list row includes sender, date, subject and a real preview extracted from a bounded read-only
prefix of the message body. Preview fetching uses IMAP `BODY.PEEK`, does not mark the message read,
does not load remote pictures, and does not invoke AI. Plain, encoded MIME and HTML-only bodies are
decoded to text. If no preview can be obtained, the row says so instead of repeating the subject.
Click a message or press Enter to open it and mark it read.
Use the arrow keys to change selection without opening a message. Click a checkbox to mark a row.

In the Linux desktop reader, opening an HTML message renders a static view of the body.
The desktop WebView can show tables and embedded CID images. Mail can also load public HTTPS images.
Loading a remote image can tell the sender you opened the message.
To disable this, set `remote_images = false` under `[mail]` and restart.
Use **h**, the button above the body, or the context menu to switch between HTML
and plain text. The wheel, arrows, Page Up/Down, Home and End scroll the body.
The subject and sender stay at the top. Right-click **Preview in workspace** for a
separate tab. The desktop reader shows text during loading and if rendering fails.
Use **Show HTML** to retry. The terminal continues to show plain text.

The text view lists numbered attachments. Press `1` to `9` to save one. Choose a path
(default `~/Downloads`). Existing files are kept. While reading, `r`, `R`, `f` and Delete
work as in the list. Sending or discarding a reply returns to the message.

In the desktop reader, `o` opens the HTML message in a workspace preview tab.
The older `O` shortcut uses the same internal preview and image setting.
In a terminal both keys leave the message open as text.
Click a web link in the reader or the preview tab to open it in the system browser.
In the preview tab, use Tab or Shift+Tab to select a link and Enter to open it.
Plain text URLs stay clickable across wrapped lines. The reader accepts HTTP and HTTPS links and in-message anchors.
Opening a message alone does not launch the browser.

While writing, Tab moves between To, Cc, Bcc, Subject, Attachments and the message; addresses are
separated with commas. In Attachments, type one local file and press Enter, or mark several files
in its suggestion list with Insert or Ctrl+Space (Shift+↑/↓ extends) and press Enter. Enter adds
only marked files, not an unmarked highlighted row. A file is added only once and folders cannot
be marked. Paste follows the active region: with Mail Agent focused it changes Agent input, not a
composer or reader behind it. Agent mutation previews are prepared outside the shared vault lock;
each mutation still waits for a fresh explicit approval and is never replayed automatically.
`Ctrl+S` saves the current draft to the account's Drafts mailbox. `Ctrl+Enter` queues it for sending.
Esc asks before discarding. A sent message is kept in the Sent folder, except with Gmail and Outlook, whose servers
keep it themselves. Bcc addresses are not written into the message.

## Browser

`web <query>` searches; `web go <url>` opens a URL. The browser has no tab of its own: the first
page opens it as a tab of the code tab's main area, next to the open files, and pages the agent
reads go to it in the background. Ctrl+L focuses the address bar.
Alt+T creates a page tab, Alt+W closes it, Alt+← / Alt+→ switches tabs, `b` goes back, `B` forward,
and Ctrl+F searches within the page. F3 and Shift+F3 step through matches. F5 reloads. Follow numbered links with their number and Enter.
With the mouse, a click follows a link, Ctrl+click or a middle click opens it in a new page tab
in the background, and resting the pointer on a link shows where it goes.

Searches go to Bing unless `[browser] search_url` names another engine (`{}` is the query). Links
through Bing's and DuckDuckGo's redirects are followed to their target directly, since those
redirects need JavaScript. DuckDuckGo's HTML endpoint now answers text browsers with a picture
challenge instead of results, which is why it is no longer the default.

The browser does not run JavaScript, and its cookies are in-memory only.
Agent web tools do not share browser cookies. Restored POST history entries are fetched using
GET, without saved form data.

## Local calendar

Use `/calendar` (or `calendar.open`) to enable the optional local add-on. 1–4 show
month, Monday-based week, day and the next 30 days. Click a date to select
it; double-click for day view. Use ←/→ for adjacent periods, **More → Today** for today,
↑/↓ or the wheel to select, n to add on the selected date, Enter or double-click
to edit and Delete then y to delete. Edit/delete apply to the entire recurring
series. Esc cancels. If another session changes or deletes the event during
an edit, Enter will not overwrite it. F4 prepares a separate copy of the
event or its whole repeating series. Only Enter in that new draft saves it.

In the desktop month view the agenda opens on the right when space allows.
It shows due tasks and event times with their titles. The calendar status
beside each event distinguishes local entries from synced entries. In narrow
windows the agenda moves below the grid. Use ↑/↓ to reach further entries.

Choose **More** for all available actions and views, even in a narrow pane.
Choose **More → Go to date** in any Calendar view to jump to a date without opening an event.
In the picker, use ‹ / › or PgUp/PgDn for months, « / » or [ / ] for years,
and t for today. The day is clamped to the last day of short months. Enter
or Apply moves the current view; Esc leaves the original selection untouched.

Month view shows the selected day's events and tasks below the grid, or on
the right in panes at least 112 columns wide and 14 rows tall. Click a day
to see its agenda. On empty days, click **n New** or press **n**.

### Choosing an event calendar

Once you link your primary Outlook calendar, new events default to **Outlook**.
Before linking, new events stay local. Existing local events keep their destination.
In the event form, click a calendar name or press Shift+Tab from Title and use Space
to switch between **Outlook** and **Local only**. Ctrl+S saves the choice.
The destination also applies to a list pasted into a blank new event form.

**Pending upload** means the event is queued. **Outlook ✓** means the saved
version matches the acknowledged Outlook version. Once a create request has
been sent, the event cannot switch back to local. Check Outlook before
recreating an event with an unconfirmed upload. Use **More → Sync options** to review conflicts.

Click the sync status in the header or choose **More → Sync options**.
The arrow count shows queued edits, and **!** counts items needing attention.
With **Outlook · manual**, choose **More → Sync options** then Y, sign in for this run,
and review the primary calendar and each proposed upload.
If the header says **Download only**, choose **More → Sync options** then A and explicitly
approve uploads when setting up automatic access. This can upload other
pending changes too. For individual review, use **More → Sync options** then Y. Use F5 for
the current calendar with its saved authorization. Choosing Outlook never
grants write access.

The month grid marks today with an underline, the selected date with brackets,
events with • and due tasks with □. It shows a lunar date or festival and,
when space permits, an item preview. The week grid shows occupied two- or
four-hour blocks (■). Click a time block or use PgUp/PgDn to select one on
the current date. Double-click or press Enter to start a draft in a free
block, or edit a matching event in a busy block. Timed events take priority
over all-day entries, then list order breaks ties. Press n to start a new
draft at the block's start even when busy. Nothing is saved until you
confirm the form. Esc clears the block selection; clicking a date or row
also restores the default 09:00 start. Small panes fall back to a compact
grid or just the list.
Offline Chinese lunar dates cover 1900-01-31 through 2100-12-31, including
leap months (L). The 24 solar terms for 1901–2100 use the dates in the
[Hong Kong Observatory tables](https://www.hko.gov.hk/tc/gts/time/conversion1_text.htm).

In month, week and date pickers, 休 (H) marks a day off and 班 (W) a make-up
workday in mainland China. The selected date shows details even when the cell
is too narrow for a badge. Only dates explicitly listed in the State Council
General Office notices for 2020–2027 are marked, including the 2020 Spring
Festival extension. No days off are inferred from festivals or weekends.
These tables work offline; source references are in `personal/china_schedule.rs`.

Tab between fields. Click a ▾ field or press Space or F2 for a date/time, recurrence
or reminder picker. Arrows move by day or week, PgUp/PgDn by month,
and [ / ] by year. This also works for Todo due dates. For
times, Tab switches between the date, hours and minutes; use arrows or +/−.
Space or Enter applies a pick, Esc returns without changing the draft. Ctrl+S
applies the current pick and saves the form. Enter in the form still saves. The single-line syntax below also works for quick entry.

For both new and existing events, the form starts on Title, followed by Start,
End, Repeat, Alert and Category. All-day events show All day and Through in
the same positions. The pipe-separated format keeps its original order.

Enter `2027-01-04 09:30 +09:00 | Planning | weekly | 15 | 10:15`. The start
and title are required. Omit the offset to use the local offset at that instant.
The optional fifth field is the exclusive end, in the same offset. Use HH:MM
for a later time that day or specify the date too, e.g.
`2027-01-04 23:30 +09:00 | Review | once | | 2027-01-05 01:00`.
Old entries and omitted ends default to 60 minutes. Editing shows the end.
On new events, **Today**, **Tomorrow** and **In a week** change the start
date directly in the form. The time and time zone stay as entered.
An explicit end date moves by the same number of days. Save with **Ctrl+S**.

To add several events, select a day in Calendar and paste lines like these.

```text
09:30 Team meeting
14:00 Design review
2028-04-12 10:00 | Planning | once | 15 | 11:30
```

The first two use the selected date. A full event uses its own date.
Plain titles share the selected time or the default 09:00. In a blank
all-day form, plain titles create all-day events. Check the dates and times
in the preview, then press **Ctrl+S** to save all or **Esc** to cancel.

Choose **More → All day** on a date for an all-day event. Date-only starts use civil dates,
not instants. The optional Through date is **inclusive**: for example,
`2027-05-01 | Trip | once | | 2027-05-03 | travel` covers three dates.
Leave Through empty for one day. Reminders count back from local midnight.
The sixth field is an optional category: work, personal, family, travel or
health. Click Category or use F2. Each category has both a name and a color.
Spanning events appear on every covered day in month and week views but
only once per occurrence in the agenda.

Use once, daily, weekly, monthly or yearly. Missing dates such as Feb 29 in
a non-leap year are skipped. Daily, weekly, monthly and yearly durations are
limited to 1, 7, 28 and 365 days (one day for multi-weekday patterns and
364 days for a yearly weekday pattern). Reminders are 0–1439 minutes before
start and run while enabled and robotou is running.

A numeric offset stays fixed. To follow daylight saving, enter an IANA
zone instead, e.g. `2027-03-08 09:00 America/New_York | Standup | weekly | 15`.
The draft keeps the original wall clock and zone; views show local time.
Named zones use bundled rules for 1970–2099. An ambiguous or nonexistent
boundary is rejected on entry. If a later occurrence has such a boundary,
it is omitted, including its reminder, rather than guessing a time.

Advanced Repeat values can be entered directly. Reopening the picker keeps
the existing custom option. Examples:

- `daily/3#10`: every third day, ten occurrences including the first.
- `weekly/2:Mon,Fri@Sun#5`: Mondays and Fridays every other week, five
  occurrences. Weeks start Monday unless specified with `@`.
- `monthly:last~2028-12-31`: the last matching weekday of each month,
  through December 31 inclusive. Use first, second, third, fourth or last.
  `yearly:second` uses the second matching weekday of the original month.

The start date must match the pattern. Use either a count or an inclusive
end date. Numbered monthly dates after the 28th and numbered Feb 29
anniversaries are not supported. Events stay local until explicitly linked.
With Todo enabled, choose **More → Task** to add a task for the selected date, Enter or
double-click a □ task to edit it, or **Done** to complete it. To delete or
reopen a task use Todo. Calendar never deletes tasks. Task edits retain
lists, notes and subtasks and check for changes from other sessions.
Legacy records without revision data remain read-only. Press F5 to refresh
after changes in another pane.
The profile's `calendar/local.sqlite3` is local, not encrypted; turning the add-on
off does not delete it.

### Markdown memos

Use **View → Memos** or **Alt+A** and `memo`. Enable the add-on once when prompted.
The left tree groups memos by folder, including **Unfiled**. Click a folder to expand or collapse it.
Use ↑/↓ to select and ←/→ to fold or enter a folder. Click a memo to preview it on the right.
Narrow windows show the selected memo at full width. Esc returns through the current view and closes the plugin from its list.
Use **Organize memo** to assign a folder and comma-separated tags.
Move between fields with **Tab** or **Shift+Tab** and save with **Ctrl+S**.
Use **Manage folders** and **Enter** to filter by a folder or tag. In the folder list, **n** creates,
**F2** renames and **Delete** then **y** removes the folder while keeping its memos.

Choose **n** or `memo new` to create a memo. Press **Enter** or **F2** to edit it,
**Ctrl+F** to filter titles and bodies, **F5** to refresh, or **Delete** then **y** to remove it.
Cancel a filter or deletion with **Esc**.

At 72 columns or wider, selecting a row shows a [local preview](architecture/desktop-memo-list.png).
Press **Space** to expand it or [preview in a narrow window](architecture/desktop-memo-compact.png).
Use **PgUp** and **PgDn** or scroll over the preview. **Esc** returns to the list before clearing the filter.
Desktop memos use the same styles and renderer as Markdown files, including tables, highlighted code,
Mermaid diagrams and math. Scrolling past a page boundary loads the next part of the memo.
Click a link or use **Tab** and **Enter** to follow it. Anchors jump inside the memo.
Relative memo links use the active workspace root. Clicking a file link opens it locally or over SSH.
Relative memo images load automatically only in local workspaces.
Memo previews never fetch network images or read SSH workspace files. Embedded images work offline.
Without a desktop renderer, the full memo remains scrollable as basic Markdown with formula source.

With Tasks or Calendar enabled, open the memo actions menu and choose **Create task from memo title**
or **Create event from memo title**. Only the title goes into the new form. Check the date and time,
then press **Ctrl+S** to save or **Esc** to leave. Existing forms keep their edits.
Saving a new task or event also records the source memo ID in the local planner database.
With Memos enabled, select the saved item and choose **Open source memo** in the actions menu.
Renaming the memo preserves the link. If the memo was deleted, the action reports it as unavailable.
Deleting the task or event removes the link. Existing tasks and events are not matched by title.

In a memo preview, choose **Linked tasks and events**. The list shows current dates and task status.
Click a row or use the arrow keys and Enter to open the item, even after completion or rescheduling.
Press Esc or click the list heading to return to the memo.

Choose **Toolbar → Add memo ID to Agent draft** to append a summary request to the [active Agent draft](architecture/desktop-memo-agent.png).
The request contains the memo ID and leaves the title and body out. Review the entire draft before pressing
**Enter** to send it. The Agent needs separate approval to read the body. Press **Esc** to deny that request.

The [Linux editor](architecture/desktop-memo.png) opens on demand in a separate local window.
Use **Image** or **File** in either Markdown editor to insert a path or HTTP(S) URL and an optional label.
Paths in files start at the document directory. Memo paths start at the workspace root.
Choose **Browse** to list files under the document directory in local and SSH workspaces.
Local memos use the workspace root. The list follows project ignore rules and scans up to 4,096 entries.
Type to filter, then press Down and Enter to pick a path. You can also enter a path manually.
The picker shows up to 100 results and caches the list until the editor closes.
The editor loads existing and newly inserted PNG, JPEG, WebP and GIF references in the background.
Each request allows 16 paths and 2 MiB. Each editor window allows 128 file reads and 32 MiB in total.
Use **File** for a clickable link to a remote image. A memo in an SSH workspace never lists or fetches remote files automatically.
Paste an image up to 700 KiB to embed it in Markdown or a memo’s SQLite body.
WebViews that deliver dropped image files can also insert them by drag and drop.

Use the toolbar for headings, bold, italic, lists and code. Type `$x^2$` for inline math or
`$$x^2$$` on a separate line for display math. Click a formula to [edit its LaTeX](architecture/desktop-memo-formula.png).
**Ctrl+M** switches between visual editing and [Markdown source](architecture/desktop-memo-source.png).
**Ctrl+S** saves. **Esc** closes the formula field first, then offers to discard unsaved changes.

Notes live in `memo/local.sqlite3` under the local profile's data directory.
The table stores the title, Markdown body (up to 1 MiB), modification time and revision.
It is a local SQLite database, outside the mail vault. Protect it with your usual profile backups.
A stale save leaves your draft open. Copy your edits before reopening the newer version.

The visual editor uses the system WebView with bundled Tiptap and KaTeX.
Keep the workspace open while saving. The workspace holds the database connection and checks the memo revision.
Use **Ctrl+M** for Markdown source when preserving specialized formatting matters.
The terminal editor uses Markdown source with a title on the first line.
Use **Preview** or **Ctrl+M** to toggle formatting. If your terminal sends Enter for Ctrl+M, use the button.
**Home** and **End** move within a line. **Ctrl+Home** and **Ctrl+End** move to the ends of the draft.
Press **Ctrl+S** to save. After changes, press **Esc** then **y** to discard or **Esc** again to keep editing.
KaTeX supports mathematical expressions. Full LaTeX documents and custom packages are outside this editor's scope.

### Automatic sync (experimental)

Open **View → [Sync center](architecture/desktop-sync.png)** or run `sync center` in Actions.
Choose Mail, Calendar or Microsoft To Do with the mouse or **↑/↓**. **Enter** opens the module.
**S** opens its sync settings. **F5** runs just that module if selected in settings.
**H** opens the scheduler history. **Esc** returns without starting a job.
The table shows the latest scheduled or manual result for each module in this session.
In a [narrow window](architecture/desktop-sync-compact.png), select a row to see more detail.
Yellow indicates that a module needs attention or only downloads changes. A zero write count
means no cloud write was acknowledged. Press **H** for a detailed report.

Select Calendar or [To Do](architecture/desktop-sync-todo.png) to read counts from local storage.
Changing rows or closing the center drops the result without interrupting an active sync.
Viewing counts never starts sign-in or sends an upload.

- Calendar counts event series, including entries kept local before linking Outlook.
- To Do counts top-level tasks once each. **Not uploaded** covers new tasks in enabled lists.
  **Upload unconfirmed** means a create request still needs a receipt, even if its list is now paused.
  **Local / paused** includes private tasks and tasks outside the active lists.
  **Linked** means a cloud record exists. Further edits may still need syncing.

Use **More → Sync options** inside Calendar or Todo to review permissions and conflicts.

Press **Alt+S** or click **Sync now** in the status bar to run the selected
modules once, even with the timer off. The status bar counts completed modules.
Click **Syncing** to see the history. Results appear when the run finishes.
If no module is selected, Alt+S opens **Settings → Automatic sync**.
In Mail, Calendar and Todo, **Set up sync** takes you straight to that
module's checkbox. Select the modules you want, then press **Alt+S**.

After a failure, hover over **Retry failed** to see which modules need another
attempt. Click it to retry those modules once. You can also run `sync.retry`
or choose **Retry failed sync modules** in sync settings. The list tracks the
latest result per selected module in this session, including scheduled runs.
A successful sync or deselecting the module clears its failure. A Mail retry
refreshes the module as a whole. Locked vaults, missing authorization, busy
modules and changes awaiting review stay out of the retry list.

For just Calendar or Todo, press **F5** or click **F5 Sync** in that pane.
It reloads local data and uses that module's existing authorization and upload
preference. Without authorization you get sign-in options. **More → Sync options** opens
the manual review and authorization controls. A locked vault needs unlocking.
Conflicts and changes requiring approval still wait for review.

**Nothing appeared in Outlook or To Do?** Check the result for that module.
**Successful cloud writes** counts create, update and delete requests that Microsoft
acknowledged in this run. One task and its checklist can require several writes.
Zero means no write was confirmed. Check the local-only count and pending changes
even when the download succeeded.
**Download only** leaves local changes on this device. Choose **More → Sync options**,
then **A** and **Y** to authorize automatic uploads of eligible changes.
**Local only** includes items created before linking and tasks outside active
lists. Choose **More → Sync options** then **Y** for a one-time session. After sign-in,
choose to review local items, then confirm each upload separately. Confirming
creates a new cloud item and links future edits. Check for duplicates first.
Declining leaves that item private. Only supported events and ungrouped
top-level tasks without subtasks can be linked this way. Recurring tasks and
snoozed tasks need local attention and are never uploaded automatically.

Choose modules, check **enabled**, and set each interval in minutes (1–1440).
The controls apply immediately. New scheduling is opt-in. Without a `[sync]`
section the existing one-minute refresh of open, unlocked mail continues.
Once configured, the master switch and the mail switch govern periodic mail
refresh; normal interactive actions, including opening a folder, still work.

```toml
[sync]
enabled = false
startup = true
retry = true
mail = false
mail_minutes = 1
mail_desktop = false # optional on Linux, Windows and macOS
calendar = false
calendar_minutes = 5
todo = false
todo_minutes = 5
```

- **Sync selected modules now** (`sync.now`) uses the same authorizations and
  direction, even with the timer off. **Sync history** (`sync.history`) opens a
  snapshot of the last 50 results in this process: local time, module and
  outcome, not message subjects, event names, addresses or tokens.
- The active workspace drives one scheduler across tabs. A running module
  does not start twice. Sleep does not accumulate a backlog. Early retry
  probes after 15 seconds, then backs off exponentially; this detects network
  recovery on the next attempt, not via an OS network listener. Without early
  retries the first retry waits the full interval. No system service is
  installed. A detached resident robotou is still running; quit it to stop.
- **Mail** uses the existing IMAP workers and their low-priority queue. It
  checks the first page of each current folder and, with live updates on,
  the Inbox. The timer waits during composition, confirmations, account changes
  and searches. IDLE can still report Inbox changes while writing or searching.
  Locking stops live updates. No scheduled sending or deleting.
- **Calendar / To Do**: enable the relevant add-on. Create or unlock the
  shared Mail or 2FA vault. In either Calendar or Todo choose **More → Sync options**. Select **A Auto** to configure the current module.
  Use an authorized public Microsoft app with device-code support. Choose
  **N** or Enter for download only or explicitly choose **Y** for automatic
  uploads of new and edited items, **including pending changes**. Review
  the permission prompt, verify the application and account at Microsoft,
  then confirm the primary calendar or default task list. After saving the
  authorization, choose **Y** to run once with that direction, or **N** to
  defer until F5 or the next scheduled run. Select the module
  in sync settings. Repeat **A** to change direction.
- Each grant requests `offline_access` with `Calendars.Read` or `Tasks.Read`
  (or the corresponding `.ReadWrite` permission for uploads). It is sealed
  under the shared vault key in the module's `microsoft.grant` file, including
  the app ID and binding. Each scheduled run renews access and checks the
  resource ID before syncing. Locking pauses further requests; a saved vault
  passphrase may unlock it on startup. If authorization expires, use **A**
  again. **X Forget** and confirmation remove the local grant, not the
  Microsoft consent or the database binding. Revoke permissions separately in
  Microsoft account settings. Changing the default app ID does not change
  existing grants.
- **Y** on the *initial* sync screen runs one manual session instead. It
  reviews uploads individually, including cloud deletions and conflicts.
  Automatic runs never issue DELETE. Pause automatic uploads before manual
  review if you want edits to remain pending. Previously sent requests may
  still complete. Scheduler activity does not extend the vault idle timeout.

#### Microsoft To Do (experimental)

The private **default list** identifies the account. During manual sync
or authorization, choose whether to manage other lists you own. Confirm each
one separately. Declining the first question keeps existing bindings. For
an already linked list, answering No to “Keep syncing” pauses that list
without deleting data. Shared lists are excluded. A missing or newly shared
list stays pending. A rename does not change its local label or redirect sync.

A local name collision gets a numbered label, e.g. Work (2). Select that
label in task details, even when the bound list is empty. Existing private
tasks aren't adopted by name. New ungrouped tasks can sync to the default
list; a new task in a named list needs manual upload approval. Changing the
list of a linked task does **not** move it remotely; it pauses reconciliation
for that task. Restore its original label to resume.

- Titles, plain single-line notes, priority, completion and due dates sync.
  UTC midnight represents a date only. Timed deadlines and reminders use
  minute precision. A reminder without a deadline still fires in Todo.
  Local times ambiguous at a clock change or indistinguishable from a UTC
  midnight date are not uploaded. Review timed changes manually.
  Snoozes, tags, recurring tasks and unsupported formats stay local.
- Microsoft checklist items appear as one level of subtasks. Only their
  title and completion sync. Creating, changing or deleting a cloud step
  needs manual approval. Updates and deletes also require a matching ETag.
  Without a version, a local edit stays pending. A lost creation receipt
  is **not** retried automatically. Review a unique matching item before
  linking it. A removed cloud step never silently erases a local step.
- Each list has its own Graph delta cursor. All pages must succeed before
  the cursor and changed IDs are saved together. Interrupted item lookups
  resume by ID. A 410 response allows one fresh scan; an unsupported delta
  endpoint or an uncertain task creation uses a full paged list instead.
  Local tasks, cursors, sync baselines and pending changes are stored in
  **unencrypted** SQLite.

Missing items are verified by ID. After a verified remote removal,
manual review can keep a private copy or remove an unchanged local task
while retaining a recovery snapshot. Offline edits are never silently erased. Conflicts block uploads;
manual sync can keep both versions. Updates and reviewed deletions use ETags.
Creates include a random robotou linked-resource reference so lost replies
can be reconciled. If the request body was never sent, an authorized upload
can retry on the next sync. If delivery is uncertain, automatic sync checks
all pages for the reference but does not post again. Check Microsoft To Do
first, then open **u Sync → Y** for manual review. Compare the previous
attempt and the current task. Approve a retry only if the task is missing:
a delayed response can otherwise result in a duplicate. Declining leaves it
pending. A matching reference alone does not prove which version arrived.
If the returned task differs from both the last upload attempt and the
current local task, automatic sync leaves it pending. Manual review can
keep the local edit private and track the cloud task separately.
Duplicate references are isolated rather than merged or deleted.

### Outlook calendar (experimental, manual sync)

Open `calendar.open` and choose **More → Sync options**. The panel asks before connecting. Check the
calendar and each proposed change; scroll with ↑/↓ or PgDn. **Y** approves,
**N** or Enter declines. **Esc** stops further steps and returns to the
refreshed calendar. Requests already sent cannot be recalled. The command
`robotou --outlook-sync` remains available in a terminal. There is no
background service. Mail sign-in offers setup and Calendar requires its own grant.
Only use an application authorized for robotou with device code flow and
delegated Microsoft Graph `Calendars.ReadWrite` for sync. Never paste a
client secret, password or token.

- `robotou --outlook-client` saves a **public application (client) ID** to
  `outlook-client-id` in the current profile's config directory. Enter
  `clear` to reset it or press Enter to cancel. No login is performed.
  The profile default takes precedence over a distributor's build-time
  `ROBOTOU_OUTLOOK_CLIENT_ID`. Without either, Calendar uses the same public
  application ID as Mail by default. Microsoft may show **Mozilla Thunderbird**.
  Check the account and permissions. Calendar still needs its own sign-in and
  consent. Existing automatic sync grants keep their original application ID.
  If your organization restricts this app, configure an approved ID with
  `robotou --outlook-client` and set up Calendar sync again. Microsoft To Do
  still prompts for an ID when neither override is set.
- `robotou --outlook-diagnose` shows local counts and saved skip reasons
  without signing in. If you opt in to a read-only check (`Calendars.Read`),
  it checks the primary calendar binding and fetches only previously skipped
  event IDs. It does not import, edit, delete or advance the sync cursor.
  Counts are by linked event or series, not occurrence. Older records have no
  original reason; a live check describes the **current** data only.

1. Confirm sign-in, open the Microsoft verification page and check the app
   and account. Do not share the code. Access is for this invocation only;
   no refresh token is requested. You can revoke app consent in Microsoft
   account settings.
2. Verify the primary calendar owner before confirming the import. The first
   run binds one calendar to this profile. The initial UTC window covers the
   previous 90 days and next 366 days. Manual and scheduled sync use Graph
   delta links between refreshes. After 30 days, the next sync finishes the
   old window's changes, then starts a new window relative to that day's UTC
   date. Profiles from older versions do this once on their first sync.
   If Graph rejects a continuation as expired (HTTP 410), robotou starts
   a fresh scan at most once per sync. An interrupted scan resumes from
   the last saved page. Events absent from a new window stay local; absence
   alone never proves deletion. Uploads wait until the scan finishes.
   The panel refreshes on close. F5 refreshes Calendar and starts a new sync if authorized.
3. Existing private rows stay local until you choose Outlook in the form
   or approve an upload in the review. Manual sync proposes Outlook
   events, edits and deletions one at a time. Only **y** approves a
   remote write. Declined changes remain pending. A deletion can affect an
   entire series. Confirmed remote deletions remove the local row and keep a
   recovery copy in the local SQLite database. Missing pages are not deletions.
4. For conflicts, compare both versions. **Y Apply** keeps the local version private and tracks
   the Outlook version separately. If one side deleted the event, only the remaining version is kept.
   This decision leaves Outlook unchanged. **N Later** or **Enter** leaves the conflict pending.
   If the link changes during review, reopen sync and review it again. Calendar
   data, synchronization state and recovery copies are **not encrypted**.
   If automatic sync is enabled, turn it off separately in Settings.

Supports single events, all-day dates and the repeat rules above, including
intervals, multiple weekdays, counts and inclusive end dates. Relative
monthly/yearly rules must specify one weekday. One-off timed events are
sent in UTC. A series uses its own civil weekday and date even if Graph
returns a UTC start on the previous day. Supported zones include fixed
offsets, IANA regions and common Windows names such as Eastern Standard
Time, Pacific Standard Time, GMT Standard Time and AUS Eastern Standard
Time. Unknown zones and unsupported rules stay blocked. Renaming a series
does not replace its recurrence or time zone.
On the next sync, older records skipped without a reason or because of the
previous UTC-only restriction are checked again, even with an empty delta.
A missing item during this check is **not** treated as a deletion.
Unsupported or cancelled items are reported, not converted to deletions.
After Outlook reports an edited or cancelled occurrence, the whole series
stays blocked for import and upload, even across syncs. A later ordinary
occurrence or master does not prove that all exceptions are gone.
Meeting writes, unsupported recurrence changes and stale versions are
refused. There is no Microsoft To Do sync in this command.

## Plugins

Use `plugin builtin` to choose a bundled add-on such as OTP and jump to its switch in Settings.
`plugin list` shows the current runtime state separately from external plugins. Enabling a bundled
add-on takes effect immediately. Switching OTP off in Settings closes it immediately;
Mail stays active until restart to preserve drafts. Neither switch deletes private data.
The external `plugin enable` and `plugin disable` commands do not manage bundled add-ons.

A plugin is a program robotou starts and talks to: it adds commands, can show text, ask you to
pick, read and change the workspace's files, run programs there, hear events and give the agent
tools. It is a folder under `plugins/` in the config folder (beside `config.toml`) with a
`plugin.toml`. A working sample, in Python with nothing but its standard library, is
[`examples/plugins/todos`](../examples/plugins/todos): copy the folder to `plugins/todos`, then
`plugin enable todos` (agree in the confirm box) and `todos list`.

```toml
name = "ticket"                       # the folder's name: lowercase letters, digits and -
version = "0.1.0"
description = "Open the ticket named in the branch"
command = ["python3", "ticket.py"]    # run in the plugin's folder; ./x is a file in it
permissions = ["read-files"]          # what it asks robotou for (see below)

[[commands]]
id = "open"                           # plugin.ticket.open, typed as `ticket open`
title = "Open the branch's ticket"

[[commands]]
id = "find"
title = "Find a ticket"
args = "<words>"
```

`plugin list` shows the plugins found, whether each is enabled, what it asks for, its commands
and its log (`logs/plugins/<name>.log` in robotou's data folder: what it writes on its standard
error, and when it started and ended). A plugin runs only once **enabled**: `plugin enable
<name>` shows what it runs and what it asks for in the confirm box, and enables it when you agree. A plugin is a
program running **as you, not in a sandbox**: robotou's permissions gate what robotou does for it,
not what the program can do by itself, so enable only plugins you trust. `run:<program>` is shown
with a warning, since many programs can start others. When a plugin asks for
other permissions than those it was enabled with, it is not run until it is enabled again.
`plugin disable <name>` stops it and takes its commands away; `plugin reload [name]` reads the
folders again and restarts. Settings has a **Plugins** section: a button for `plugin list`, and
each MCP server of `config.toml` with its switch, its command or address, and buttons to test and
remove it. **Add an MCP server…** takes `name command arguments` (no quoting) or `name
https://address`. Changes apply after a restart, but a test (also `mcp test <name>`) starts the server
as it is in `config.toml` now, says which tools it has and stops it again.

Its commands are in the palette (`ticket: Open the branch's ticket`), on the command line
(`ticket open`) and can be bound to keys in `keymap.toml` (`plugin.ticket.open`). A plugin starts
on its first command and stops when robotou quits. If it ends by itself, robotou says so and
starts it again on the next command after 1 s, then 2, 4… up to a minute; after 5 ends within 5
minutes it waits for `plugin reload`. Settings for it go in `config.toml` under
`[plugins.<name>]`; it receives them when it starts.

**The protocol.** JSON-RPC 2.0 on the program's standard input and output, one JSON object per
line (as MCP servers over stdio); other lines are logged and ignored. robotou sends:

- `initialize {robotou_version, workspace: {root, remote, windows}, settings}`, answered with
  `{}` before anything else is sent (`remote` is the host of a remote workspace, else null);
- `command/run {id, args}` for its commands, answered with `{}` or an error, which is shown;
- `shutdown` (a notification) when it is to stop; its input is closed after.

A plugin can send `ui/notify {text}` (shown in the status line) and `ui/show {title, text,
markdown}` (a read-only tab in the editor) and `ui/pick {title, items}`: the palette offers the
items (strings) under the title, and the answer is `{choice, index}`, or `{choice: null}` when you
close it without one. With the permissions it asked for, it can ask for the
workspace's files, the editor and programs. Paths are relative to the workspace's root, and the
same requests work in a remote workspace, where they go to the host:

| Request | Answer | Needs |
| --- | --- | --- |
| `files/read {path}` | `{text}` (the editor's text when the file is open there) | `read-files` |
| `files/list {dir?}` | `{entries}` (directories end in `/`) | `read-files` |
| `files/search {pattern, dir?, max?}` | `{text}`: `path:line: text` lines | `read-files` |
| `editor/active {}` | `{path, line, selection}` or `null` | `read-files` |
| `editor/open {path, line?}` | `{}` | — |
| `files/write {path, text}` | `{}` | `write-files` |
| `editor/edit {path, old, new}` | `{}`: `old` must occur once | `write-files` |
| `process/run {command, timeout_secs?}` | `{ok, text}`: runs out of sight in the workspace's folder | `run`, or `run:<program>` for that program alone, with no `;`, `&`, `\|`, `$`, `<`, `>` and the like (a program such as `git` can itself start others, so this is no sandbox) |

<a id="quark-plugin-files"></a>

**Quark plugin files.** With the add-on enabled, use `quark:/` paths from either workspace.
These requests run on the client. Give each request a unique JSON-RPC id. Request the
necessary drive-wide permissions in `plugin.toml` and enable the plugin again after changes.
Workspace file permissions alone grant no access through this API.

| Request | Answer | Needs |
| --- | --- | --- |
| `files/list {"dir":"quark:/docs"}` | `{entries}` with a trailing slash for folders | `quark-read` |
| `files/read {"path":"quark:/docs/note.txt"}` | `{text, version}` | `quark-read` |
| `files/write {"path":"quark:/docs/note.txt","text":"hello"}` | `{version}` on creation | `quark-write` |

To replace a file, include the last returned `version` in the write parameters.
Stale versions fail. Omitting the version creates a new file only. For binary files,
read with `"encoding":"base64"` and use `base64` in place of `text` in both directions.
The limit is 2 MiB per file before encoding. Use only trusted plugins.

Built-in panes use `ctx.open_file("quark:/docs/note.txt")` for interactive editing.
For programmatic access call `ctx.quark_files("files/read", json!({"path":"quark:/docs/note.txt"}))`
and poll the returned handle's `rx.try_recv()` from the pane tick. Keep the handle until
completion. Listing and saving use the same methods and parameters as the plugin table.

A plugin that lists `events = ["saved", "changed", "workspace"]` in `plugin.toml` is told of
them, and started on the first one: `event/saved {path}` (a file saved in the editor),
`event/changed {paths}` or `{all: true}` (the files' watch), and `event/workspace {closed}` then
`{opened}` (each a `{root, remote, windows}`) when you switch workspaces.

**Tools for the agent.** A plugin can give the agent tools, declared in `plugin.toml`:

```toml
[[tools]]
name = "ticket_of_branch"             # the agent sees plugin__ticket__ticket_of_branch
description = "The ticket the current branch names"
input_schema = { type = "object", properties = { branch = { type = "string" } } }
```

robotou calls it with `tools/call {name, arguments}` and expects MCP's answer: `{content: [{type:
"text", text}], isError}`. **MCP servers** give the agent their tools too: each `[mcp.<name>]` of
`config.toml` is started with robotou (in the workspace's folder) and asked for its tools
(`tools/list`); the agent sees them as `mcp__<name>__<tool>`:

```toml
[mcp.github]
command = ["github-mcp-server", "stdio"]   # on Windows, name a .cmd in full (npx.cmd)
env = { GITHUB_TOKEN = "..." }             # optional
# enabled = false                          # to keep it from starting
```

A server reached over HTTP has an address instead of a command:

```toml
[mcp.tracker]
url = "https://mcp.example.com/mcp"
api_key_file = "~/.config/robotou/keys/tracker.key"   # or api_key_env, or api_key_command
```

The key, if it wants one, comes from the same places as a provider's (see "Agent") and is sent as
`Authorization: Bearer`. It goes to that address only: redirects are not followed, and a key is not
sent over plain `http://` except to this machine. Servers that need signing in with a browser
(OAuth), and the older HTTP+SSE transport, are not supported. What the agent gives a tool leaves
this machine for that server.

The agent shows a plugin or MCP tool's name, provider and arguments before approval.
**Approve all** can allow later calls to that tool within the chat. Shell commands requested via
`run_command` need individual approval unless you enable `agent auto` or `agent full`. Plugins and servers with a command run on this machine, also in a remote
workspace. `plugin list` lists the MCP servers, whether they run, their tools and their logs
(`logs/plugins/mcp-<name>.log`); one that ends is started again on its next tool call, with the same
back-off as plugins.

## Address book

Press Alt+A, type `contacts` and enable the plugin when prompted. Press **n** to add a contact,
**Enter** or **F2** to edit, **Ctrl+F** to search and **F5** to refresh.
Double-click a contact to edit it. Scroll over the details to read them without changing the selection.
Press **Delete** then **y** to remove the selected contact and its relationships.
The name is required. Use a local JPEG or PNG for the avatar. For a company or related person,
press **Ctrl+Space**, select with arrows, then press **Tab** to accept.
Use **Add field** for a custom field such as QQ or a license plate, **Add relationship** for a relationship,
and **Remove pair** to remove the selected pair. **Tab** and **Shift+Tab** move between fields.
Close suggestions with **Esc** before saving with **Ctrl+S**.
After changes, press **Esc** then **y** to discard or **Esc** again to keep editing.

With Mail enabled, select a contact with an email address and choose **Write email to contact**.
The composer uses the current account. Unlock Mail if prompted. Only the recipient is filled in.
An existing draft stays open with its original recipients. Review the address before sending.

While reading a message, choose **More → Open sender in address book**.
This uses a single From address. Display names and Reply-To addresses are ignored.
An unknown address opens a new contact form. Save it only if you want to keep the contact.

If several contacts share the address, select one and choose **Prefer this contact for this email address**.
The choice survives a restart. Use **Clear preferred sender contact** to see all matches again.
Changing the preferred contact's email or deleting the contact clears the choice.

Selecting a contact shows a vCard QR code beside or below the details.
Enlarge the window if the code cannot fit. It includes the name, phone, email, organization,
job title and address. Custom fields, relationships and photos stay private.
The plugin stores contacts in the local profile’s SQLite database without encryption.

## Support

Choose **Help → Sponsor Robotou**. Left and Right switch between PayPal and Alipay.
Contributions are optional. Esc returns to the workspace.
