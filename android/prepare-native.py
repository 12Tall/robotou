"""Prepare a native Android build without npm, JavaScript or WebView."""
import hashlib
import io
from pathlib import Path
import runpy
import sys
import urllib.request
import zipfile

root = Path(__file__).resolve().parent
runpy.run_path(str(root / 'prepare-servers.py'))
folder = root / 'native/vendor'
url = 'https://codeload.github.com/termux/termux-app/zip/refs/tags/v0.118.3'
if len(sys.argv) > 1:
    archive = Path(sys.argv[1]).read_bytes()
else:
    with urllib.request.urlopen(url, timeout=90) as response:
        archive = response.read(32 * 1024 * 1024)
if hashlib.sha256(archive).hexdigest() != 'debd53a911c30f578c5b3600e5609a22b576491b20ce632e155457596ee1d291':
    raise SystemExit('Unexpected Termux source archive checksum')
with zipfile.ZipFile(io.BytesIO(archive)) as z:
    prefix = 'termux-app-0.118.3/'
    for path in z.namelist():
        if not path.endswith('.java'):
            continue
        if path.startswith(prefix+'terminal-emulator/src/main/java/com/termux/terminal/'):
            # SSH supplies the PTY. Exclude local process management, JNI,
            # reflection, queues and the upstream Android log sink.
            if Path(path).stem not in {'TerminalBuffer', 'TerminalColorScheme', 'TerminalColors',
                                       'TerminalEmulator', 'TerminalOutput', 'TerminalRow',
                                       'TextStyle', 'KeyHandler', 'WcWidth'}:
                continue
            dest = 'terminal'
        elif path == prefix+'terminal-view/src/main/java/com/termux/view/TerminalRenderer.java':
            dest = 'view'
        else:
            continue
        out = folder / 'vt/com/termux' / dest / Path(path).name
        out.parent.mkdir(exist_ok=True, parents=True)
        data = z.read(path)
        if out.name == 'TerminalEmulator.java':
            data = data.replace(b'String.format("SGR unknown', b'String.format(Locale.ROOT, "SGR unknown')
            # Any-event tracking (1003) also accepts wheel reports. We never send pointer motion.
            data = data.replace(b'case 1002:\n                return DECSET_BIT_MOUSE_TRACKING_BUTTON_EVENT;',
                                b'case 1003:\n            case 1002:\n                return DECSET_BIT_MOUSE_TRACKING_BUTTON_EVENT;')
            data = data.replace(b'String.format("\\033[<%d;', b'String.format(Locale.ROOT, "\\033[<%d;')
        out.write_bytes(data)
    (folder/'assets').mkdir(exist_ok=True)
    (folder/'assets/termux-LICENSE.md').write_bytes(z.read(prefix+'LICENSE.md'))
print('Verified Termux v0.118.3 terminal emulator and Canvas renderer')
