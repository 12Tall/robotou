"""Exercise local file and folder pickers using an isolated profile."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from PIL import Image, ImageChops, ImageGrab
import desktop_tray as x11
from desktop_workspace import type_text


def verify(exe, home, output):
    project = home / "work"
    project.mkdir()
    output.mkdir(parents=True, exist_ok=True)
    config = home / "config"
    config.mkdir()
    (config / "config.toml").write_text(
        '[ui]\nlanguage="zh-CN"\n[desktop]\ntray=false\ncalendar_wallpaper=false\n'
        '[vault]\nremember=false\n')
    docs = project / "Design notes"
    docs.mkdir()
    for folder in ("Archive", "Research", "实验数据"):
        (project / folder).mkdir()
    for name in ("2026 年度回顾.md", "Interface draft.md", "模型评审.md", "notes.txt", "README.md", "实验结果.csv"):
        (docs / name).write_text("Only the chosen file opens.\n")
    (project / "README.md").write_text("Workspace notes")
    (home / "Project Alpha").mkdir()
    check = home / "Project Alpha" / "chosen.txt"
    check.write_text("Chosen folder")
    (home / "团队资料").mkdir()
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                     "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), XDG_CONFIG_HOME=str(config), ROBOTOU_HOME=str(home),
               ROBOTOU_DISPLAY="gui", ROBOTOU_SINGLE_INSTANCE="0", LANG="C.UTF-8",
               SHELL="/bin/bash", WINIT_X11_SCALE_FACTOR="1")
    screen = x11.screen = x11.display.Display()
    app = subprocess.Popen([exe, "--fresh", str(project)], cwd=project, env=env)

    def click(win, x, y):
        point = screen.screen().root.translate_coords(win, x, y)
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=point.x, y=point.y)
        for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
            x11.xtest.fake_input(screen, event, 1)
        screen.sync()

    def shot(name, win):
        time.sleep(.4)
        g = win.get_geometry()
        xy = screen.screen().root.translate_coords(win, 0, 0)
        ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(xy.x, xy.y, xy.x+g.width, xy.y+g.height)).save(output/(name+".png"))

    try:
        win = x11.window()
        win.configure(width=1240, height=760)
        x11.key("Escape")
        x11.key("f", "Alt_L")
        x11.key("Down")
        x11.key("Return")
        time.sleep(.45)
        # At 1240 × 760, check README, then descend into Design notes.
        click(win, 103, 153)
        time.sleep(.25)
        click(win, 166, 99)
        time.sleep(.5)
        x11.key("Down")
        x11.key("Down")
        x11.key("space", "Control_L")
        x11.key("Down", "Shift_L")
        shot("multi", win)
        x11.key("F6")
        x11.key("Home")
        x11.key("Delete")
        x11.key("z", "Control_L")
        x11.key("Down")
        shot("review", win)
        win.configure(width=590, height=500)
        screen.sync()
        shot("review-compact", win)
        x11.key("Escape")
        shot("multi-compact", win)
        x11.key("Escape")
        shot("cleared", win)
        x11.key("Escape")
        win.configure(width=1240, height=760)
        screen.sync()
        time.sleep(.4)
        x11.key("f", "Alt_L")
        x11.key("Down")
        x11.key("Return")
        time.sleep(.5)
        click(win, 103, 153)
        time.sleep(.25)
        click(win, 166, 99)
        time.sleep(.45)
        click(win, 103, 99)
        time.sleep(.25)
        click(win, 115, 62)
        time.sleep(.3)
        # Remove the first path and click Undo twice. The second click must
        # remain on the disabled button, never open the restored batch.
        click(win, 139, 81)
        time.sleep(.25)
        click(win, 250, 45)
        time.sleep(.25)
        click(win, 250, 45)
        time.sleep(.25)
        x11.key("End")
        x11.key("Return")
        shot("batch", win)
        x11.key("End")
        x11.key("w")
        x11.key("s", "Control_L")
        x11.wait_for(lambda: "opens.w" in (docs / "Interface draft.md").read_text(), "marked file not active")
        x11.key("BackSpace")
        x11.key("s", "Control_L")
        x11.key("Left", "Alt_L")
        x11.key("End")
        x11.key("r")
        x11.key("s", "Control_L")
        x11.wait_for(lambda: (project / "README.md").read_text().startswith("Workspace notesr"),
                     "the earlier directory's mark did not open")
        assert (docs / "README.md").read_text() == "Only the chosen file opens.\n"
        x11.key("f", "Alt_L")
        x11.key("Down")
        x11.key("Return")
        time.sleep(.45)
        type_text("design")
        time.sleep(.4)
        x11.key("Tab")
        time.sleep(.5)
        x11.key("Down")
        x11.key("Down")
        shot("files", win)
        win.configure(width=590, height=500)
        screen.sync()
        shot("compact", win)
        win.configure(width=1240, height=760)
        screen.sync()
        time.sleep(.3)
        click(win, 1080, 62)
        shot("parent", win)
        type_text("design")
        time.sleep(.5)
        x11.key("Tab")
        time.sleep(.5)
        type_text("interface")
        time.sleep(.4)
        x11.key("Tab")
        time.sleep(.4)
        x11.key("Return")
        time.sleep(.5)
        shot("opened", win)
        x11.key("End")
        x11.key("q")
        x11.key("s","Control_L")
        x11.wait_for(lambda: "opens.q" in (docs / "Interface draft.md").read_text(), "wrong file opened")
        x11.key("f", "Alt_L")
        x11.key("Return")
        time.sleep(.55)
        for _ in range(3):
            x11.key("Down")
        shot("folders", win)
        x11.key("Escape")
        x11.key("f", "Alt_L")
        x11.key("Return")
        type_text("project")
        time.sleep(.55)
        x11.key("Return", "Control_L")
        time.sleep(.8)
        shot("switched", win)
        x11.key("f", "Alt_L")
        x11.key("Down")
        x11.key("Return")
        time.sleep(.5)
        x11.key("Down")
        x11.key("Return")
        time.sleep(.6)
        x11.key("End")
        x11.key("z")
        x11.key("s", "Control_L")
        x11.wait_for(lambda: "folderz" in check.read_text(), "wrong workspace opened")
        on_disk = check.read_text()
        type_text(" unsaved notes")
        for name in ("Architecture.md", "CHANGELOG.md", "README.md", "main.rs",
                     "接口文档.md", "验收计划.md", "需求分析.md"):
            (check.parent / name).write_text("Local draft fixture")
        x11.key("f", "Alt_L")
        x11.key("Down")
        x11.key("Return")
        time.sleep(.55)
        for _ in range(8):
            x11.key("Insert")
        type_text("main.rs")
        shot("agent-filter", win)
        x11.key("F6")
        shot("agent-review", win)
        # If a marked path goes missing the whole batch stays in review.
        source = check.parent / "main.rs"
        moved = source.rename(check.parent / "moved.rs")
        x11.key("a")
        shot("agent-missing", win)
        moved.rename(source)
        # Use the visible Add to Agent draft button. No provider is configured.
        click(win, 538, 45)
        shot("versions", win)
        # Enter defaults to cancelling. Re-open from the same selection, then
        # use the compact dialog to capture the editor text.
        x11.key("Return")
        shot("versions-back", win)
        x11.key("a")
        win.configure(width=455, height=440)
        screen.sync()
        shot("versions-compact", win)
        x11.key("e")
        win.configure(width=1240, height=760)
        screen.sync()
        time.sleep(.45)
        type_text("Review these changes")
        shot("agent", win)
        x11.key("F6")
        shot("agent-next", win)
        x11.key("F6", "Shift_L")
        shot("agent-back", win)

        def references(frame):
            with Image.open(output / (frame + ".png")) as picture:
                return picture.crop((940, 570, 1230, 690))

        assert ImageChops.difference(references("agent"), references("agent-next")).getbbox()
        assert not ImageChops.difference(references("agent"), references("agent-back")).getbbox()
        assert check.read_text() == on_disk
        print("Picker, version choice, cancellation, snapshot without saving and Agent draft paging passed")
    finally:
        app.terminate()
        app.wait(timeout=6)
        screen.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        verify(str(Path(sys.argv[1]).resolve()), Path(tmp), Path(sys.argv[2]))
