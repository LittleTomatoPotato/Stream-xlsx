"""Run with the locally built stream_xlsx_py extension on PYTHONPATH."""

import tempfile
import unittest
from pathlib import Path
from zipfile import ZIP_DEFLATED, ZipFile

import polars as pl
import stream_xlsx_py as sx


class FastReaderTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = str(Path(tmp.name) / "order.xlsx")
        with ZipFile(self.path, "w", ZIP_DEFLATED) as book:
            sheets, rels = [], []
            for i in (1, 2):
                sheets.append(f'<sheet name="S{i}" sheetId="{i}" r:id="rId{i}"/>')
                rels.append(
                    f'<Relationship Id="rId{i}" Target="worksheets/sheet{i}.xml" '
                    'Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet"/>'
                )
                values = ["name"] + [f"{i}&amp;&#x5355;{n}" for n in range(4096)]
                rows = "".join(
                    f'<row r="{r}"><c r="A{r}" t="inlineStr"><is><t>{v}</t></is></c></row>'
                    for r, v in enumerate(values, 1)
                )
                book.writestr(
                    f"xl/worksheets/sheet{i}.xml",
                    f'<worksheet><dimension ref="A1:A4097"/><sheetData>{rows}</sheetData></worksheet>',
                )
            book.writestr(
                "xl/workbook.xml",
                '<workbook xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">'
                f'<sheets>{"".join(sheets)}</sheets></workbook>',
            )
            book.writestr("xl/_rels/workbook.xml.rels", f'<Relationships>{"".join(rels)}</Relationships>')

    def test_sheet_order(self):
        for opts in ({}, {"fast_parallelism": None}, {"fast_parallelism": 1}, {"fast_parallelism": 4}):
            for schema in (None, {"name": pl.String}):
                with self.subTest(opts=opts, schema=schema):
                    reader = sx.read_xlsx(self.path, batch_size=113, fast=True, schema=schema, **opts)
                    for i in (1, 2):
                        if i == 2:
                            reader.select_sheet("S2")
                        actual = [v for frame in reader for v in frame["name"]]
                        self.assertEqual(actual, [f"{i}&单{n}" for n in range(4096)])

    def test_zero_limit(self):
        with self.assertRaisesRegex(ValueError, "fast_parallelism"):
            sx.read_xlsx(self.path, fast=True, fast_parallelism=0)
