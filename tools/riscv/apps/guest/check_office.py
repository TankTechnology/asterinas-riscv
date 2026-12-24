#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Exercise the installed Debian office suite without touching the user's profile."""

import os
import re
import subprocess
import tempfile
from pathlib import Path
from xml.etree import ElementTree
from zipfile import ZipFile


def document(kind, body, content):
    # Keep the XML declaration for LibreOffice filter detection.
    return f"""<?xml version="1.0" encoding="UTF-8"?>
<office:document office:version="1.3"
        office:mimetype="application/vnd.oasis.opendocument.{kind}"
        xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
        xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
        xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
        xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
        xmlns:of="urn:oasis:names:tc:opendocument:xmlns:of:1.2"
        xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0">
        <office:body><office:{body}>{content}</office:{body}></office:body>
        </office:document>"""


def fixtures():
    box = 'svg:x="2cm" svg:y="2cm" svg:width="12cm" svg:height="4cm"'
    slides = "".join(
        f'<draw:page draw:name="Slide{i}"><draw:frame {box}><draw:text-box>'
        f"<text:p>Megrez {i}</text:p></draw:text-box></draw:frame></draw:page>"
        for i in range(1, 4)
    )
    table = """
        <table:table table:name="Budget"><table:table-row>
        <table:table-cell office:value-type="float"
            office:value="6"><text:p>6</text:p></table:table-cell>
        <table:table-cell office:value-type="float"
            office:value="7"><text:p>7</text:p></table:table-cell>
        <table:table-cell table:formula="of:=[.A1]*[.B1]"
            office:value-type="float" office:value="42"><text:p>42</text:p></table:table-cell>
        </table:table-row></table:table>"""
    drawing = (
        f'<draw:page draw:name="Diagram"><draw:rect {box}>'
        "<text:p>Megrez Draw</text:p></draw:rect></draw:page>"
    )
    return {
        "writer.fodt": ("docx", document("text", "text", "<text:p>星绽办公</text:p>")),
        "calc.fods": ("xlsx", document("spreadsheet", "spreadsheet", table)),
        "impress.fodp": ("pptx", document("presentation", "presentation", slides)),
        "draw.fodg": ("odg", document("graphics", "drawing", drawing)),
        "math.mml": (
            "odf",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<math xmlns="http://www.w3.org/1998/Math/MathML">'
            "<mrow><mn>6</mn><mo>+</mo><mn>7</mn></mrow></math>",
        ),
    }


def verify(path):
    with ZipFile(path) as package:
        if package.testzip():
            raise ValueError(f"Invalid ZIP member in {path}")

        def xml(name):
            return ElementTree.fromstring(package.read(name))

        if path.stem == "writer":
            return "星绽办公" in "".join(xml("word/document.xml").itertext())
        if path.stem == "calc":
            sheet = xml("xl/worksheets/sheet1.xml")
            cell = sheet.find(".//{*}c[@r='C1']")
            return (
                cell is not None
                and cell.findtext("{*}f") == "A1*B1"
                and cell.findtext("{*}v") == "42"
            )
        if path.stem == "impress":
            return all(
                f"Megrez {i}" in "".join(xml(f"ppt/slides/slide{i}.xml").itertext())
                for i in range(1, 4)
            )
        content = xml("content.xml")
        if path.stem == "draw":
            rect = content.find(".//{*}rect")
            return rect is not None and "Megrez Draw" in "".join(rect.itertext())
        if path.stem == "math":
            return (
                [n.text for n in content.findall(".//{*}mn")] == ["6", "7"]
                and content.findtext(".//{*}mo") == "+"
            )
        raise ValueError(f"Unknown fixture {path.name}")


def check(work):
    def convert(fmt, *inputs):
        subprocess.run(
            [
                "libreoffice",
                f"-env:UserInstallation={(work / 'profile').as_uri()}",
                "--headless",
                "--norestore",
                "--convert-to",
                fmt,
                *inputs,
            ],
            cwd=work,
            check=True,
            timeout=120,
        )

    saved = []
    for name, (fmt, source) in fixtures().items():
        path = work / name
        path.write_text(source, encoding="utf-8")
        convert(fmt, path)
        output = path.with_suffix("." + fmt)
        if not verify(output):
            raise ValueError(f"Unexpected content in {output}")
        saved.append(output)
    convert("pdf", *saved)
    for path in saved:
        pdf = path.with_suffix(".pdf").read_bytes()
        pages = len(re.findall(rb"/Type\s*/Page\b", pdf))
        expected = 3 if path.stem == "impress" else 1
        if not pdf.startswith(b"%PDF-") or pages != expected:
            raise ValueError(f"Unexpected PDF for {path.name}, found {pages} pages")
        print(f"{path.name} reopened and exported ({pages} pages)")


if __name__ == "__main__":
    if os.geteuid() == 0:
        raise SystemExit("Run as the desktop user")
    with tempfile.TemporaryDirectory(prefix="megrez-office-") as directory:
        check(Path(directory))
