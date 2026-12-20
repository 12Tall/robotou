"""Fetch the two official static builds used by the Android setup dialog."""
import hashlib
from pathlib import Path
import urllib.request

version = 'v0.8.1'
folder = Path(__file__).resolve().parent / 'server-dist'
folder.mkdir(exist_ok=True)
for arch, checksum in {
    'aarch64': 'b8df0e1208a32909423043d5ad4978449ed61fe3e744cd2b89385fbee0b20807',
    'x86_64': '665383a3b62adec42f10be8c0f3a2e96dbd4b54ec74fefa8b5959e73426fd325'
}.items():
    file = folder / f'robotou-{arch}-unknown-linux-musl.tar.gz'
    if not file.exists():
        address = f'https://github.com/12Tall/robotou/releases/download/{version}/{file.name}'
        with urllib.request.urlopen(address, timeout=120) as response:
            data = response.read(32 * 1024 * 1024)
        if hashlib.sha256(data).hexdigest() != checksum:
            raise SystemExit(f'Invalid download for {arch}')
        file.write_bytes(data)
    if hashlib.sha256(file.read_bytes()).hexdigest() != checksum:
        raise SystemExit(f'Invalid digest for {file}')
    print(f'{arch} {version} verified')
