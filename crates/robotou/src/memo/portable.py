# PyQt6 is also used by the desktop HTML preview. This editor needs no
# browser, service, file URL access or additional Qt WebEngine installation.
if portable:
    from PyQt6.QtCore import Qt
    from PyQt6.QtGui import (QAction, QFont, QImage, QKeySequence, QTextDocument,
                             QTextListFormat, QShortcut)
    from PyQt6.QtWidgets import (QApplication, QLineEdit, QMainWindow, QMessageBox,
                                 QPlainTextEdit, QStackedWidget, QTextEdit, QVBoxLayout, QWidget)

    class LocalDocument(QTextDocument):
        def loadResource(self, kind, url):
            return QImage()

    class Editor(QMainWindow):
        def __init__(self):
            super().__init__()
            self.original = current_note()
            title, body = self.original
            self.setWindowTitle((title or tr("New memo", "新建备忘录")) + " · Robotou")
            self.resize(900, 640)
            panel = QWidget()
            self.setCentralWidget(panel)
            layout = QVBoxLayout(panel)
            self.title = QLineEdit(title)
            self.title.setPlaceholderText(tr("Title (required)", "标题（必填）"))
            self.title.setAccessibleName(self.title.placeholderText())
            self.title.returnPressed.connect(lambda: self.stack.currentWidget().setFocus())
            layout.addWidget(self.title)
            self.stack = QStackedWidget()
            layout.addWidget(self.stack)
            self.visual = QTextEdit()
            self.visual.setDocument(LocalDocument(self.visual))
            self.visual.setAcceptRichText(False)
            self.visual.setPlaceholderText(tr("Write a memo…", "写备忘录…"))
            self.source = QPlainTextEdit()
            self.stack.addWidget(self.visual)
            self.stack.addWidget(self.source)
            self.load_visual(body)
            toolbar = self.addToolBar(tr("Formatting", "格式"))
            toolbar.setMovable(False)

            def button(label, key, action):
                item = QAction(label, self)
                if key:
                    item.setShortcut(QKeySequence(key))
                item.triggered.connect(lambda: action())
                toolbar.addAction(item)
                return item

            button(tr("Save", "保存"), "Ctrl+S", self.save)
            self.toggle = button(tr("Markdown source", "Markdown 源码"), "Ctrl+M", self.switch)
            toolbar.addSeparator()
            self.styles = [
                button(tr("Bold", "加粗"), "Ctrl+B", self.bold),
                button(tr("Italic", "斜体"), "Ctrl+I",
                       lambda: self.visual.setFontItalic(not self.visual.fontItalic())),
                button(tr("Heading", "标题"), "", self.heading),
                button(tr("List", "列表"), "", lambda: self.visual.textCursor().createList(
                    QTextListFormat.Style.ListDisc)),
            ]
            toolbar.addSeparator()
            button(tr("Close", "关闭"), "Esc", self.close)
            if sys.platform == "darwin":
                for key, action in (("Meta+S", self.save), ("Meta+M", self.switch)):
                    QShortcut(QKeySequence(key), self, activated=action)
            self.visual.setFocus() if title else self.title.setFocus()

        def bold(self):
            bold = self.visual.fontWeight() >= QFont.Weight.Bold
            self.visual.setFontWeight(QFont.Weight.Normal if bold else QFont.Weight.Bold)

        def heading(self):
            c = self.visual.textCursor()
            fmt = c.blockFormat()
            level = 0 if fmt.headingLevel() else 2
            fmt.setHeadingLevel(level)
            c.setBlockFormat(fmt)
            c.select(c.SelectionType.BlockUnderCursor)
            self.visual.setTextCursor(c)
            self.visual.setFontWeight(QFont.Weight.Bold if level else QFont.Weight.Normal)
            size = self.font().pointSizeF()
            self.visual.setFontPointSize((size if size > 0 else 11) * (1.4 if level else 1))
            c.clearSelection()
            self.visual.setTextCursor(c)

        def load_visual(self, text):
            self.raw = text
            self.visual.document().setMarkdown(text, QTextDocument.MarkdownFeature.MarkdownNoHTML)
            self.visual.document().setModified(False)

        def body(self):
            if self.stack.currentIndex():
                return self.source.toPlainText()
            # Preserve the exact Markdown on a title-only save or view change.
            if not self.visual.document().isModified():
                return self.raw
            return self.visual.toMarkdown()

        def switch(self):
            if self.stack.currentIndex():
                self.load_visual(self.source.toPlainText())
                self.stack.setCurrentIndex(0)
                self.toggle.setText(tr("Markdown source", "Markdown 源码"))
            else:
                self.source.setPlainText(self.body())
                self.stack.setCurrentIndex(1)
                self.toggle.setText(tr("Visual editor", "可视化编辑"))
            for action in self.styles:
                action.setEnabled(self.stack.currentIndex() == 0)
            self.stack.currentWidget().setFocus()

        def save(self):
            title, body = self.title.text().strip(), self.body()
            ok, message = persist({"title": title, "body": body})
            self.statusBar().showMessage(message)
            if ok:
                self.original = (title, body)
                self.title.setText(title)
                self.setWindowTitle(title + " · Robotou")
                if not self.stack.currentIndex():
                    self.raw = body
                    self.visual.document().setModified(False)
            elif not title or len(title.encode()) > 1024:
                self.title.setFocus()

        def closeEvent(self, event):
            if self.original != (self.title.text(), self.body()):
                choices = QMessageBox.StandardButton
                answer = QMessageBox.question(self, "Robotou", tr(
                    "Discard unsaved changes?", "放弃尚未保存的更改？"),
                    choices.Discard | choices.Cancel, choices.Cancel)
                if answer != choices.Discard:
                    event.ignore()
                    return
            event.accept()

    app = QApplication([])
    window = Editor()
    window.show()
    code = app.exec()
    db.close()
    sys.exit(code)
