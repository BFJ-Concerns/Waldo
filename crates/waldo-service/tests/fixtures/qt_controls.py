"""Two Qt windows of one process with the same controls in each.

Every change rewrites the record, a JSON object at the path given that holds
what the controls of each window show, so a test reads which window its action
reached.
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


record = Path(sys.argv[1])
state = {}


def save():
    record.write_text(json.dumps(state))


def open_window(key):
    held = state[key] = {"text": "", "pressed": 0, "chosen": "", "level": 0}

    def hold(name, value):
        held[name] = value
        save()

    window = QWidget()
    window.setWindowTitle(f"Waldo Qt window {key}")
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
save()
sys.exit(application.exec())
