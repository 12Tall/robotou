"""Interactive, local screen capture. Only explicit copy or OTP import writes pixels/text to stdout."""
import queue
import struct
import sys
import tempfile
import threading
import tkinter as tk
from tkinter import filedialog, messagebox
from PIL import ImageEnhance, ImageGrab

ZH = sys.argv[1:2] == ["zh-CN"]
BG, FG, GREEN = "#17202c", "#e6edf5", "#54e0b2"
LIMIT = 25_000_000


def tr(en, cn):
    return cn if ZH else en


def grab():
    # XWayland can return a blank root. Use the compositor's own capture facility.
    if sys.platform == "linux" and os.getenv("WAYLAND_DISPLAY"):
        kde = "KDE" in os.getenv("XDG_CURRENT_DESKTOP", "").upper()
        backends = ["spectacle", "grim", "gnome-screenshot"] if kde else ["grim", "gnome-screenshot", "spectacle"]
        failure = None
        for backend in backends:
            if not shutil.which(backend):
                continue
            try:
                if backend == "grim":
                    data = subprocess.check_output(["grim", "-"], timeout=10)
                    return Image.open(io.BytesIO(data)).convert("RGB")
                with tempfile.TemporaryDirectory() as tmp:
                    path = os.path.join(tmp, "selection.png")
                    args = ["spectacle", "-b", "-n", "-f", "-o", path] if backend == "spectacle" else [backend, "-f", path]
                    subprocess.run(args, check=True, timeout=15, stdout=subprocess.DEVNULL)
                    with Image.open(path) as shot:
                        return shot.convert("RGB")
            except (OSError, subprocess.SubprocessError) as error:
                # A compositor may not implement grim's protocol.
                if backend != "grim":
                    raise
                failure = error
        if failure is not None:
            raise failure
        raise RuntimeError("No desktop capture backend")
    return ImageGrab.grab().convert("RGB")


def photo(image):
    stream = io.BytesIO()
    image.save(stream, "PNG", compress_level=1)
    return tk.PhotoImage(data=stream.getvalue())


def button(parent, title, action, primary=False):
    b = tk.Button(parent, text=title, command=action, bg=GREEN if primary else BG,
                  fg=BG if primary else FG, activebackground="#3a5065", activeforeground="white",
                  padx=10, pady=6, relief="flat", bd=0, cursor="hand2", highlightthickness=0)
    b.pack(side="left", padx=2, pady=3)
    return b


class Overlay:
    def __init__(self, root, frame):
        self.root, self.frame = root, frame
        self.image = self.box = self.anchor = None
        self.mode = "select"
        self.w, self.h = root.winfo_screenwidth(), root.winfo_screenheight()
        self.sx, self.sy = frame.width / self.w, frame.height / self.h
        preview = frame.resize((self.w, self.h))
        self.dim = photo(ImageEnhance.Brightness(preview).enhance(.40))
        self.preview = photo(preview)
        root.title("Robotou Capture")
        root.attributes("-fullscreen", True)
        root.attributes("-topmost", True)
        root.geometry(f"{self.w}x{self.h}+0+0")
        c = self.canvas = tk.Canvas(root, bg=BG, cursor="crosshair", highlightthickness=0)
        c.pack(fill="both", expand=True)
        c.create_image(0, 0, image=self.dim, anchor="nw")
        c.create_text(self.w//2, 32, fill="white", tags="intro", font=("Sans", 12),
                      text=tr("Drag to select   ·   Ctrl+A full screen   ·   Esc cancel",
                              "拖动框选   ·   Ctrl+A 全屏   ·   Esc 取消"))
        c.bind("<Button-1>", self.begin)
        c.bind("<B1-Motion>", self.drag)
        c.bind("<ButtonRelease-1>", self.release)
        c.bind("<Double-Button-1>", lambda e: self.copy())
        c.bind("<Button-3>", lambda e: self.escape())
        root.bind("<Escape>", lambda e: self.escape())
        root.bind("<Return>", lambda e: self.copy())
        root.bind("<Control-a>", lambda e: self.select_all())
        root.bind("<Control-s>", lambda e: self.save())
        root.bind("<Key-o>", lambda e: self.ocr())
        root.bind("<Key-l>", lambda e: self.scroll())
        self.bar = tk.Frame(root, bg=BG)
        self.long_button = button(self.bar, tr("Scroll  L", "长截图  L"), self.scroll)
        button(self.bar, tr("OCR  O", "提取文字  O"), self.ocr)
        button(self.bar, "OTP", lambda: self.copy(b"Q"))
        button(self.bar, tr("Save  Ctrl+S", "保存  Ctrl+S"), self.save)
        button(self.bar, tr("Cancel", "取消"), root.destroy)
        button(self.bar, tr("Copy  ↵", "复制  ↵"), self.copy, True)
        root.deiconify()
        root.after(80, lambda: self.mode == "select" and self.canvas.focus_force())
        root.update_idletasks()
        root.focus_force()

    def escape(self):
        if self.mode == "scroll":
            self.finish(False)
        else:
            self.root.destroy()

    def begin(self, e):
        self.canvas.focus_force()
        if self.mode != "select":
            return
        self.bar.place_forget()
        self.canvas.delete("intro", "box")
        self.image = None
        self.anchor = e.x, e.y

    def drag(self, e):
        if self.anchor:
            self.draw(self.anchor, (e.x, e.y))

    def draw(self, start, end):
        x, r = sorted((start[0], min(self.w, max(0, end[0]))))
        y, b = sorted((start[1], min(self.h, max(0, end[1]))))
        c = self.canvas
        c.delete("box", "intro")
        self.rect = x, y, r, b
        self.box = round(x*self.sx), round(y*self.sy), round(r*self.sx), round(b*self.sy)
        if r <= x or b <= y:
            return
        # Blit the selected pixels from the frozen Tk image instead of PNG-encoding every drag.
        self.crop = tk.PhotoImage(width=r-x, height=b-y)
        self.crop.tk.call(str(self.crop), "copy", str(self.preview), "-from", x, y, r, b)
        c.create_image(x, y, image=self.crop, anchor="nw", tags="box")
        c.create_rectangle(x, y, r, b, outline=GREEN, width=2, tags="box")
        for a in (x, r):
            for z in (y, b):
                c.create_rectangle(a-3, z-3, a+3, z+3, fill=GREEN, outline=BG, tags="box")
        size = f"{self.box[2]-self.box[0]} × {self.box[3]-self.box[1]}"
        y0 = y-26 if y >= 26 else y+3
        c.create_rectangle(x, y0, x+118, y0+22, fill=BG, outline="", tags="box")
        c.create_text(x+7, y0+11, text=size, anchor="w", fill=FG, tags="box")

    def release(self, e):
        if self.anchor:
            self.drag(e)
            self.anchor = None
            self.use_box()

    def select_all(self):
        if self.mode == "select":
            self.draw((0, 0), (self.w, self.h))
            self.use_box()

    def use_box(self):
        self.canvas.focus_force()
        if min(self.box[2]-self.box[0], self.box[3]-self.box[1]) < 3:
            return
        self.image = self.frame.crop(self.box)
        self.tools()

    def tools(self):
        _, y, r, b = self.rect
        self.bar.update_idletasks()
        h, w = self.bar.winfo_reqheight()+6, self.bar.winfo_reqwidth()
        top = b+4 if b+h < self.h else y-h if y >= h else self.h-h
        self.bar.place(x=max(0, min(r-w, self.w-w)), y=top)
        self.bar.lift()

    def ready(self):
        return self.mode in ("select", "review") and self.image is not None

    def copy(self, target=b"I"):
        if not self.ready():
            return
        if self.image.width*self.image.height > LIMIT:
            messagebox.showerror("Robotou", tr("Too large to copy. Save as PNG.", "图片过大，请保存为 PNG。"))
            return
        sys.stdout.buffer.write(target + struct.pack(">II", *self.image.size))
        sys.stdout.buffer.write(self.image.convert("RGBA").tobytes())
        self.root.destroy()

    def save(self):
        if not self.ready():
            return
        path = filedialog.asksaveasfilename(parent=self.root, defaultextension=".png",
                                            filetypes=[("PNG", "*.png")], initialfile="Robotou.png")
        if path:
            try:
                self.image.save(path, "PNG")
            except OSError:
                messagebox.showerror("Robotou", tr("Could not save PNG", "无法保存 PNG 文件"))
                return
            sys.stdout.buffer.write(b"S")
            self.root.destroy()

    def scroll(self):
        if self.mode != "select" or self.image is None:
            return
        x, y, r, b = self.rect
        if min(r-x, b-y) < 100:
            messagebox.showinfo("Robotou", tr("Select at least 100 × 100", "请至少框选 100 × 100"))
            return
        self.mode = "scroll"
        self.previous, self.parts, self.height = self.image, [self.image], self.image.height
        self.root.withdraw()
        self.panel = win = tk.Toplevel(self.root, bg=BG)
        win.title("Robotou Scroll")
        win.overrideredirect(True)
        win.attributes("-topmost", True)
        self.status = tk.Label(win, fg=FG, bg=BG, padx=7, width=33, anchor="w")
        self.status.pack(side="left")
        button(win, tr("Cancel", "取消"), lambda: self.finish(False))
        button(win, tr("Done", "完成"), lambda: self.finish(True), True)
        win.bind("<Escape>", lambda e: self.finish(False))
        win.update_idletasks()
        # Keep controls above the region. For full-screen captures exclude the
        # covered top band from matching. Appended rows always come from below.
        top = max(0, y-win.winfo_reqheight()-5)
        win.geometry(f"+{max(0, r-win.winfo_reqwidth())}+{top}")
        self.skip = max(0, round((top+win.winfo_reqheight()+4-y)*self.sy))
        self.notice()
        self.timer = self.root.after(400, self.poll)

    def notice(self, text=None):
        self.status.config(text=f"{self.height}px   " + (text or tr("Scroll down slowly", "请缓慢向下滚动")))

    def poll(self):
        if self.mode != "scroll":
            return
        if self.sample() is not False:
            self.timer = self.root.after(350, self.poll)

    def sample(self):
        """True for aligned frames, None to retry, False to stop automatic capture."""
        try:
            frame = grab()
            if frame.size != self.frame.size:
                raise RuntimeError()
            current = frame.crop(self.box)
            bounds = (0, self.skip, current.width, current.height)
            strip, dy = stitch(self.previous.crop(bounds), current.crop(bounds))
            if dy:
                if (self.height+dy)*current.width > LIMIT or self.height+dy > 50000:
                    self.notice(tr("Limit reached", "已达尺寸上限"))
                    return False
                self.parts.append(strip)
                self.height += dy
                self.previous = current
            self.notice()
            return True
        except ValueError:
            self.notice(tr("Scroll back a little", "未匹配，请向上回滚一点"))
            return None
        except (OSError, RuntimeError, subprocess.SubprocessError):
            self.notice(tr("Capture interrupted", "截屏已中断"))
            return False

    def finish(self, keep):
        self.root.after_cancel(self.timer)
        # The last wheel event can fall between periodic samples.
        if keep and not self.sample():
            if not messagebox.askyesno("Robotou", tr(
                    "The last view could not be added. Keep the part captured so far?",
                    "最后一屏无法拼接，是否只保留已截取的部分？"), parent=self.panel):
                self.timer = self.root.after(350, self.poll)
                return
        self.panel.destroy()
        self.mode = "select"
        if keep:
            self.image = Image.new("RGB", (self.image.width, self.height))
            y = 0
            for part in self.parts:
                self.image.paste(part, (0, y))
                y += part.height
            self.mode = "review"
            self.canvas.delete("box")
            preview = self.image.copy()
            preview.thumbnail((max(1, self.w-24), max(1, self.h-108)))
            self.crop = photo(preview)
            self.canvas.create_image(self.w//2, self.h//2-15, image=self.crop)
            self.canvas.create_text(self.w//2, 16, fill=FG, text=f"{self.image.width} × {self.height}")
            self.long_button.pack_forget()
            self.rect = (0, 0, self.w//2+self.bar.winfo_reqwidth()//2, self.h)
        self.parts = []
        self.root.deiconify()
        self.root.focus_force()
        self.tools()

    def ocr(self):
        if not self.ready():
            return
        original = self.mode
        self.mode = "ocr"
        win = tk.Toplevel(self.root, bg=BG)
        win.title(tr("Extract text", "提取文字"))
        win.attributes("-topmost", True)
        win.geometry(f"{min(620,self.w-20)}x{min(420,self.h-40)}+20+20")
        body = tk.Text(win, bg=BG, fg=FG, insertbackground=FG, wrap="word", padx=12, pady=10)
        body.insert("1.0", tr("Recognizing locally…", "正在本地识别…"))
        body.config(state="disabled")

        def back(*_):
            self.mode = original
            win.destroy()
            self.root.focus_force()
        def copy_text():
            value = body.get("1.0", "end-1c").strip()
            if value:
                sys.stdout.buffer.write(b"T"+value.encode("utf-8"))
                self.root.destroy()
        controls = tk.Frame(win, bg=BG)
        controls.pack(side="bottom", fill="x")
        button(controls, tr("Back", "返回"), back)
        copy = button(controls, tr("Copy text", "复制文字"), copy_text, True)
        copy.config(state="disabled")
        body.pack(fill="both", expand=True)
        win.protocol("WM_DELETE_WINDOW", back)
        win.bind("<Escape>", back)
        win.grab_set()
        win.update_idletasks()
        body.focus_force()
        results = queue.Queue()
        image = self.image
        def work():
            try:
                results.put((True, recognize(image, ZH)))
            except Exception as error:
                results.put((False, str(error)))
        def show():
            if results.empty():
                win.after(80, show)
                return
            ok, value = results.get()
            body.config(state="normal")
            body.delete("1.0", "end")
            body.insert("1.0", value or tr("No text found", "未识别到文字"))
            if ok and value:
                copy.config(state="normal")
                win.bind("<Control-Return>", lambda e: copy_text())
        threading.Thread(target=work, daemon=True).start()
        win.after(80, show)


def main():
    root = tk.Tk()
    root.withdraw()
    if sys.argv[2:3] == ["file"]:
        path = filedialog.askopenfilename(parent=root, filetypes=[("Images", "*.png *.jpg *.jpeg *.webp *.bmp")])
        if path:
            with Image.open(path, formats=["PNG", "JPEG", "WEBP", "BMP"]) as source:
                if source.width * source.height > LIMIT:
                    sys.stdout.buffer.write(b"Esize")
                else:
                    pixels = source.convert("RGBA").tobytes()
                    sys.stdout.buffer.write(b"Q" + struct.pack(">II", *source.size) + pixels)
        root.destroy()
        return
    closed = threading.Event()
    def watch():
        os.read(0, 1)
        closed.set()
    def check():
        if closed.is_set():
            root.destroy()
        else:
            root.after(500, check)
    threading.Thread(target=watch, daemon=True).start()
    check()
    try:
        frame = grab()
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        sys.stdout.buffer.write(b"Ebackend" if str(error) == "No desktop capture backend" else b"Epermission")
        root.destroy()
        return
    Overlay(root, frame)
    root.mainloop()


if __name__ == "__main__":
    main()
