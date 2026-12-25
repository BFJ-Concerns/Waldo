"""Two Qt windows of one process with the same controls in each.

Every change rewrites the record, a JSON object at the path given that holds
what the controls of each window show, so a test reads which window its action
reached.

Given a title after the path, the two windows both have it, and so does a
third with no controls, for which Qt publishes no accessible window, unless
"two" follows the title. The record then holds the size of each under "sizes",
by which a test tells which is which.
"""

import json
from pathlib import Path
import sys

from PySide6.QtWidgets import (
    QApplication,
    QLineEdit,
    QListWidget,
    QPushButton,
    QSlider,
    QVBoxLayout,
    QWidget,
)
from PySide6.QtCore import Qt
from PySide6.QtGui import QRasterWindow


record = Path(sys.argv[1])
shared_title = sys.argv[2] if len(sys.argv) > 2 else None
state = {}


def save():
    record.write_text(json.dumps(state))


def hold_size(key, event):
    size = event.size()
    state.setdefault("sizes", {})[key] = [size.width(), size.height()]
    save()


class Window(QWidget):
    key = ""

    def resizeEvent(self, event):
        super().resizeEvent(event)
        if shared_title:
            hold_size(self.key, event)


class BareWindow(QRasterWindow):
    def resizeEvent(self, event):
        super().resizeEvent(event)
        hold_size("bare", event)


def open_window(key):
    held = state[key] = {"text": "", "pressed": 0, "chosen": "", "level": 0}

    def hold(name, value):
        held[name] = value
        save()

    window = Window()
    window.key = key
    window.setWindowTitle(shared_title or f"Waldo Qt window {key}")
    window.resize(420, 320)
    column = QVBoxLayout(window)

    entry = QLineEdit()
    entry.setAccessibleName("Waldo Qt field")
    entry.textChanged.connect(lambda text: hold("text", text))

    choices = QListWidget()
    choices.setAccessibleName("Waldo Qt choices")
    choices.addItems(["Alpha", "Beta", "Gamma"])
    choices.itemSelectionChanged.connect(
        lambda: hold("chosen", " ".join(item.text() for item in choices.selectedItems()))
    )

    level = QSlider(Qt.Orientation.Horizontal)
    level.setAccessibleName("Waldo Qt level")
    level.setRange(0, 10)
    level.valueChanged.connect(lambda value: hold("level", value))

    button = QPushButton("Waldo Qt button")
    button.clicked.connect(lambda: hold("pressed", held["pressed"] + 1))

    for widget in (entry, choices, level, button):
        column.addWidget(widget)
    window.show()
    return window


application = QApplication(sys.argv[:1])
windows = [open_window(key) for key in ("one", "two")]
if shared_title and "two" not in sys.argv[3:]:
    bare = BareWindow()
    bare.setTitle(shared_title)
    bare.resize(420, 320)
    bare.show()
    windows.append(bare)
save()
sys.exit(application.exec())
