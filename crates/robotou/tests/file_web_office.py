"""Optional Linux capability probe for an installed Writer and PDF text extractor."""

import os
from pathlib import Path
import secrets
import subprocess
import tempfile
import time

import uno
from com.sun.star.connection import NoConnectException
from com.sun.star.beans import PropertyValue


def properties(**options):
    return tuple(PropertyValue(Name=k, Value=v) for k, v in options.items())


def check_document(desktop, root):
    odt = root / "fixture.odt"
    pdf = root / "fixture.pdf"

    def load(url):
        doc = desktop.loadComponentFromURL(
            url, "_blank", 0, properties(Hidden=True, MacroExecutionMode=0)
        )
        if doc is None:
            raise RuntimeError("Writer could not open the temporary document")
        return doc

    doc = load("private:factory/swriter")
    try:
        doc.Text.String = "Original document"
        doc.storeAsURL(odt.as_uri(), properties(FilterName="writer8"))
    finally:
        doc.close(True)

    before = odt.read_bytes()
    doc = load(odt.as_uri())
    try:
        doc.Text.String = "Edited document"
        if odt.read_bytes() != before or not doc.isModified():
            raise RuntimeError("An unsaved edit must leave the source untouched")
        doc.store()
        if odt.read_bytes() == before or doc.isModified():
            raise RuntimeError("A saved change was not detected")
    finally:
        doc.close(True)

    doc = load(odt.as_uri())
    try:
        if doc.Text.String != "Edited document":
            raise RuntimeError("Reopened text differs from the saved edit")
        doc.storeToURL(pdf.as_uri(), properties(FilterName="writer_pdf_Export"))
    finally:
        doc.close(True)
    text = subprocess.check_output(["pdftotext", pdf, "-"], timeout=10)
    if text.strip() != b"Edited document":
        raise RuntimeError("PDF text differs from the saved edit")


def main(root):
    pipe = "pipe,name=robotou_" + secrets.token_hex(16) + ";urp;"
    profile = "-env:UserInstallation=" + (root / "profile").as_uri()
    env = dict(os.environ, HOME=str(root), SAL_USE_VCLPLUGIN="svp")
    subprocess.run(["soffice", profile, "--version"], env=env, timeout=10, check=True)
    process = subprocess.Popen(
        ["soffice", profile, "--headless", "--norestore", "--accept=" + pipe],
        env=env,
    )
    desktop = None
    try:
        local = uno.getComponentContext()
        resolver = local.ServiceManager.createInstanceWithContext(
            "com.sun.star.bridge.UnoUrlResolver", local
        )
        deadline = time.monotonic() + 15
        while True:
            try:
                context = resolver.resolve("uno:" + pipe + "StarOffice.ComponentContext")
                break
            except NoConnectException:
                if process.poll() is not None or time.monotonic() >= deadline:
                    raise
                time.sleep(0.1)
        desktop = context.ServiceManager.createInstanceWithContext(
            "com.sun.star.frame.Desktop", context
        )
        check_document(desktop, root)
    finally:
        try:
            if desktop is not None:
                desktop.terminate()
        finally:
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.terminate()
                process.wait(timeout=5)
    print("Writer save, reopen and PDF export passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        main(Path(directory).resolve())
