# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

"""Check both languages of the Android access disclosure and notification."""

from pathlib import Path
import re
import unittest
from xml.etree import ElementTree


RES = Path(__file__).resolve().parent / "native/res"


class MessageTest(unittest.TestCase):
    def test_access_disclosures_and_units(self):
        for locale, timeout, units in [
            ("values", "six hours", "B KiB MiB GiB TiB"),
            ("values-ru", "шесть часов", "Б КиБ МиБ ГиБ ТиБ"),
        ]:
            with self.subTest(locale=locale):
                root = ElementTree.parse(RES / locale / "android.xml")
                strings = {s.get("name"): s.text for s in root.findall("string")}
                self.assertEqual(re.findall(r"%\d+\$s", strings["confirm_lan"]), ["%1$s", "%2$s"])
                self.assertIn("%1$s", strings["lan_hosts"])
                for service in ("confirm_foreground", "lan_service"):
                    prompt = strings["confirm_lan"] + strings[service]
                    self.assertEqual(prompt.count(timeout), 1)
                self.assertNotEqual(strings["screen_lock"], strings["authentication_failed"])
                items = root.findall("string-array[@name='transfer_units']/item")
                self.assertEqual([item.text for item in items], units.split())
