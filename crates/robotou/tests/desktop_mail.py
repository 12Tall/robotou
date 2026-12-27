"""Exercise the actual Linux mail reader with a disposable loopback IMAP fixture."""
import os
from pathlib import Path
import subprocess
import sys
import time

from PIL import ImageGrab
import desktop_tray as x11


def verify(exe, home, output, fallback):
    project = home / "northstar"
    project.mkdir()
    config = home / "config"
    config.mkdir()
    (config / "config.toml").write_text(
        '[ui]\nlanguage="zh-CN"\n[desktop]\ntray=false\nintegrated_titlebar=false\ncalendar_wallpaper=false\n'
        '[vault]\nremember=false\n[addons.mail]\nenabled=true\n')
    env = {k: os.environ[k] for k in ("PATH", "DISPLAY", "XAUTHORITY", "DBUS_SESSION_BUS_ADDRESS",
                                     "LD_LIBRARY_PATH", "XDG_RUNTIME_DIR") if k in os.environ}
    env.update(HOME=str(home), XDG_CONFIG_HOME=str(config), ROBOTOU_HOME=str(home),
               ROBOTOU_DISPLAY="gui", ROBOTOU_SINGLE_INSTANCE="0", LANG="C.UTF-8",
               SHELL="/bin/bash", WINIT_X11_SCALE_FACTOR="1", GIO_USE_VFS="local", NO_AT_BRIDGE="1")
    opener = home / "xdg-open"
    opener.write_text('#!/bin/sh\necho "$1" >> "$HOME/browser-opened"\n')
    opener.chmod(0o755)
    env["PATH"] = str(home) + os.pathsep + env["PATH"]
    env["ROBOTOU_PREVIEW_PYTHON"] = "/usr/bin/false"
    if fallback:
        # The fixture only runs on X11. Force the renderer to fail GTK initialization.
        env["GDK_BACKEND"] = "wayland"
    screen = x11.screen = x11.display.Display()
    app = subprocess.Popen([exe, "--fresh", str(project)], cwd=project, env=env)

    def frame():
        g = window.get_geometry()
        return ImageGrab.grab(xdisplay=env["DISPLAY"], bbox=(0, 0, g.width, g.height))

    def snapshot(name):
        time.sleep(.3)
        assert app.poll() is None
        image = frame()
        if output:
            image.save(output / (name + ".png"))
        return image

    def resize(width, height):
        window.configure(width=width, height=height)
        screen.sync()
        time.sleep(.2)

    def command(name):
        x11.key("a", "Alt_L")
        for c in name:
            x11.key(c)
        x11.key("Return")
        time.sleep(.35)

    def click(x, y, button=1):
        x11.xtest.fake_input(screen, x11.X.MotionNotify, x=x, y=y)
        for event in (x11.X.ButtonPress, x11.X.ButtonRelease):
            x11.xtest.fake_input(screen, event, button)
        screen.sync()
        time.sleep(.18)

    banner = (18, 72, 89)
    badge = (81, 223, 162)
    footer = (109, 74, 136)

    def pixels(image, color):
        return sum(n for n, c in image.getcolors(1 << 22) if c == color)

    def visible(color):
        return pixels(frame(), color) > 150

    def check_link(image, x):
        # Only an explicit click may invoke the fixture's browser stub.
        opened = home / "browser-opened"
        assert not opened.exists()
        top = next(y for y in range(image.height) if image.getpixel((x, y)) == banner)
        click(x, top + 14)
        x11.wait_for(opened.exists, "mail link did not reach the browser")
        assert opened.read_text().splitlines() == ["https://example.test/meeting?day=22&room=B"]
        opened.unlink()

    try:
        window = x11.window()
        resize(1350, 810)
        x11.key("Escape")
        command("mail")
        for char in "localtest":
            x11.key(char)
        x11.key("Return")
        x11.wait_for(lambda: frame().getpixel((87, 127)) == (219, 230, 243),
                     "mail vault did not open")
        time.sleep(.4)
        x11.key("Down")
        x11.key("Return")
        x11.wait_for(lambda: visible((34, 74, 91)), "message list not loaded")
        if not fallback:
            snapshot("list")
            click(590, 171, 3)
            first_row = (600, 180, 748, 198)
            single = snapshot("list-menu")
            click(696, 314)  # More actions
            more = snapshot("list-more")
            assert more.crop(first_row).tobytes() != single.crop(first_row).tobytes()
            click(707, 369)  # Back to menu
            x11.wait_for(lambda: pixels(frame().crop((600, 308, 730, 322)), (219, 230, 243)) > 300,
                         "return did not restore the previous selection")
            x11.key("Escape")
            x11.key("a", "Control_L")
            click(590, 171, 3)
            batch = snapshot("batch-menu")
            assert batch.crop(first_row).tobytes() != single.crop(first_row).tobytes()
            x11.key("Escape")
            x11.key("Escape")
            x11.key("Home")
        click(590, 189)
        if fallback:
            # The broken helper must leave the text part readable.
            time.sleep(1)
            failed = snapshot("fallback")
            assert not pixels(failed, banner)
            assert pixels(failed.crop((660, 198, 1268, 216)), (114, 204, 220)) > 100
            assert len(failed.crop((790, 268, 1250, 418)).getcolors(65536)) > 20
            print("Mail text fallback passed")
            return
        x11.wait_for(lambda: visible(banner), "HTML banner not painted")
        image = snapshot("reader")
        assert pixels(image, badge) > 200, "missing embedded CID image"
        assert pixels(image, (224, 238, 241)) > 4000, "table missing"
        assert visible(footer), "idle Agent took space from the reader"
        check_link(image, 900)
        # A brief change and immediate return should keep the same pixels.
        window.configure(width=1296, height=774)
        screen.sync()
        time.sleep(.06)
        intermediate = frame()
        window.configure(width=1350, height=810)
        screen.sync()
        if output:
            intermediate.save(output / "resize.png")
        assert pixels(intermediate, banner) > 4000, "HTML disappeared during resize"
        time.sleep(.5)
        assert visible(badge), "return to known size lost the embedded image"
        click(875, 711)
        x11.wait_for(lambda: not visible(footer) and visible(badge), "Agent did not expand")
        snapshot("agent")
        x11.key("x")
        x11.key("Escape")
        time.sleep(.25)
        assert not visible(footer) and visible(badge), "Agent input was hidden"
        x11.key("j", "Control_L")
        x11.key("u", "Control_L")
        x11.key("Escape")
        x11.wait_for(lambda: visible(footer), "cleared Agent did not fold")
        click(900, 241, 3)
        menu = snapshot("menu")
        assert menu.crop((810, 213, 1230, 458)).tobytes() != image.crop(
            (810, 213, 1230, 458)).tobytes(), "message obscured its context menu"
        x11.key("Right")
        more = snapshot("reader-more")
        assert more.crop((900, 238, 1080, 338)).tobytes() != menu.crop(
            (900, 238, 1080, 338)).tobytes()
        x11.key("Left")
        x11.key("Escape")
        x11.wait_for(lambda: visible(banner), "reader hidden after closing menu")
        x11.key("h")
        text = snapshot("text")
        assert not pixels(text, badge) and not pixels(text, banner)
        click(718, 207)
        x11.wait_for(lambda: visible(banner), "mouse did not restore HTML")
        resize(810, 540)
        x11.wait_for(lambda: visible(badge), "narrow reader missing inline image")
        snapshot("compact")
        click(300, 117)
        x11.wait_for(lambda: not visible(badge), "HTML leaked onto the message list")
        tabs = snapshot("compact-list")
        assert tabs.getpixel((212, 111)) == (114, 204, 220)
        click(630, 117)
        agent = snapshot("compact-agent")
        assert agent.getpixel((549, 111)) == (114, 204, 220) and not pixels(agent, badge)
        x11.key("F6")
        x11.wait_for(lambda: frame().getpixel((212, 111)) == (114, 204, 220),
                     "F6 did not return to the list")
        click(451, 117)
        x11.wait_for(lambda: visible(badge), "reader tab did not restore HTML")
        x11.key("F10", "Shift_L")
        x11.key("Right")
        snapshot("compact-more")
        x11.key("Escape")
        x11.key("Escape")
        x11.wait_for(lambda: visible(badge), "menu cancellation changed the open message")
        click(480, 319, 5)
        x11.wait_for(lambda: not visible(badge), "wheel did not move body")
        x11.key("End")
        end = snapshot("end")
        assert pixels(end, footer) > 4000 and not pixels(end, banner)
        click(300, 117)
        x11.wait_for(lambda: not visible(footer), "footer leaked into list")
        x11.key("F6")
        x11.wait_for(lambda: visible(footer), "switching regions lost scroll position")
        x11.key("g", "Control_L")
        # Sample the right padding, clear of the centered reader glyphs.
        x11.wait_for(lambda: frame().getpixel((685, 111)) == (114, 204, 220),
                     "reader tab did not fill the hidden Agent's space")
        click(300, 117)
        x11.wait_for(lambda: not visible(footer), "two-tab layout did not switch")
        x11.key("Escape")
        x11.wait_for(lambda: visible(footer), "Esc did not return to the open message")
        x11.key("g", "Control_L")
        x11.wait_for(lambda: frame().getpixel((685, 111)) != (114, 204, 220),
                     "Ctrl+G did not restore the Agent tab")
        x11.key("Home")
        x11.wait_for(lambda: visible(badge), "Home did not restore image")
        x11.key("w", "Shift_L")
        assert visible(badge), "retired shortcut closed the reader"
        x11.key("Escape")
        x11.wait_for(lambda: not visible(banner), "reader pixels leaked into list")
        x11.key("Down")
        x11.key("Return")
        plain = snapshot("plain")
        assert not pixels(plain, banner)
        assert len(plain.crop((270, 198, 750, 368)).getcolors(65536)) > 20
        x11.key("Escape")
        x11.key("Up")
        x11.key("Return")
        x11.wait_for(lambda: visible(badge), "HTML message did not reopen")
        x11.key("o")
        x11.wait_for(lambda: pixels(frame().crop((0, 0, 810, 160)), banner) > 500,
                     "workspace tab did not open")
        tab = snapshot("tab")
        assert pixels(tab, badge) > 150
        check_link(tab, 480)
        print("Mail HTML, CID, Agent folding, compact tabs, scroll restoration and local preview passed")
    except Exception:
        if app.poll() is None:
            snapshot("failure")
        raise
    finally:
        app.terminate()
        app.wait(timeout=6)
        screen.close()
        assert not (home / "browser-opened").exists(), "reader launched a browser"


if __name__ == "__main__":
    for fallback in (False, True):
        with subprocess.Popen([sys.argv[2]], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              text=True) as fixture:
            try:
                home = fixture.stdout.readline().strip()
                assert home
                verify(str(Path(sys.argv[1]).resolve()), Path(home),
                       Path(sys.argv[3]) if len(sys.argv) > 3 else None, fallback)
            finally:
                fixture.stdin.close()
            assert fixture.wait(timeout=10) == 0, "IMAP fixture or remote image check failed"
