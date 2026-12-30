"""Offline positive and counter-probes for the signed update feed builder."""

import importlib.util
import io
from pathlib import Path
import unittest
from unittest import mock
import xml.etree.ElementTree as ET


SPEC = importlib.util.spec_from_file_location(
    "publish_sparkle", Path(__file__).with_name("publish-sparkle.py"))
PUBLISH = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PUBLISH)


class FeedTests(unittest.TestCase):
    def test_only_the_feed_is_written_after_public_asset_verification(self):
        client = mock.Mock()
        archive = b"notarized"
        url = PUBLISH.release_url("0.3.0", "app.zip")
        prior, _ = PUBLISH.feed_with_item(None, "0.2.26", "old.zip", "signed", 11)
        stored = [prior, "etag"]

        def read(_client, key, limit):
            self.assertEqual(key, "appcast.xml")
            return tuple(stored)

        def write(**kwargs):
            self.assertEqual(kwargs["Key"], "appcast.xml")
            self.assertEqual(kwargs["IfMatch"], "etag")
            stored[0] = kwargs["Body"]

        client.put_object.side_effect = write
        with mock.patch.object(PUBLISH, "current_object", side_effect=read), \
                mock.patch.object(PUBLISH, "public_digest") as verify:
            verify.side_effect = ValueError("unavailable")
            with self.assertRaisesRegex(ValueError, "unavailable"):
                PUBLISH.publish(client, "0.3.0", "app.zip", "signed", archive)
            client.put_object.assert_not_called()
            verify.assert_called_once_with(url, archive)
            verify.reset_mock(side_effect=True)
            feed, unchanged = PUBLISH.publish(client, "0.3.0", "app.zip", "signed", archive)
            self.assertFalse(unchanged)
            self.assertEqual(verify.call_args_list, [
                mock.call(url, archive),
                mock.call(PUBLISH.BASE + "/appcast.xml", feed),
                mock.call(PUBLISH.LEGACY_BASE + "/appcast.xml", feed),
                mock.call(url, archive),
            ])
            self.assertEqual(PUBLISH.publish(client, "0.3.0", "app.zip", "signed", archive),
                             (feed, True))
            client.put_object.assert_called_once()

    def test_public_digest_sends_a_named_user_agent(self):
        payload = b"published archive"

        def open_public(request, timeout):
            self.assertEqual(timeout, 60)
            self.assertEqual(request.get_header("User-agent"),
                             "devserial-release-verifier/1.0")
            return io.BytesIO(payload)

        with mock.patch.object(PUBLISH.urllib.request, "urlopen",
                               side_effect=open_public) as open_url:
            PUBLISH.public_digest("https://example.com/archive.zip", payload)
        open_url.assert_called_once()

    def test_new_feed_and_idempotent_republication(self):
        feed, repeated = PUBLISH.feed_with_item(
            None, "0.2.5", "app.zip", "signature", 123)
        self.assertFalse(repeated)
        root = ET.fromstring(feed)
        item = root.find("channel/item")
        self.assertEqual(item.findtext(f"{{{PUBLISH.SPARKLE}}}version"), "0.2.5")
        self.assertEqual(item.findtext(f"{{{PUBLISH.SPARKLE}}}minimumSystemVersion"),
                         "12.0.0")
        self.assertEqual(item.find("enclosure").get("url"),
                         "https://github.com/metaneutrons/devserial/releases/download/devserial-v0.2.5/app.zip")
        unchanged, repeated = PUBLISH.feed_with_item(
            feed, "0.2.5", "app.zip", "signature", 123)
        self.assertTrue(repeated)
        self.assertEqual(unchanged, feed)

    def test_migrate_legacy_feed_preserves_signed_history(self):
        old, _ = PUBLISH.feed_with_item(None, "0.2.26", "old.zip", "original", 11)
        old = old.replace(PUBLISH.release_url("0.2.26", "old.zip").encode(),
                          (PUBLISH.BASE + "/old.zip").encode())
        old = old.replace(PUBLISH.BASE.encode(), PUBLISH.LEGACY_BASE.encode())
        self.assertEqual(PUBLISH.feed_with_item(
            old, "0.2.26", "old.zip", "original", 11), (old, True))
        feed, repeated = PUBLISH.feed_with_item(old, "0.2.27", "new.zip", "next", 12)
        self.assertFalse(repeated)
        channel = ET.fromstring(feed).find("channel")
        self.assertEqual(channel.findtext("link"), PUBLISH.BASE + "/appcast.xml")
        current, previous = channel.findall("item/enclosure")
        self.assertEqual(current.get("url"), PUBLISH.release_url("0.2.27", "new.zip"))
        self.assertEqual(previous.attrib,
                         ET.fromstring(old).find("channel/item/enclosure").attrib)
        self.assertEqual(PUBLISH.feed_with_item(
            feed, "0.2.27", "new.zip", "next", 12), (feed, True))

    def test_same_version_cannot_switch_tag_or_repository(self):
        feed, _ = PUBLISH.feed_with_item(None, "0.2.5", "app.zip", "original", 123)
        for modified in (feed.replace(b"download/devserial-v0.2.5", b"download/latest"),
                         feed.replace(b"metaneutrons/devserial/", b"other/devserial/")):
            with self.assertRaisesRegex(ValueError, "conflicts"):
                PUBLISH.feed_with_item(modified, "0.2.5", "app.zip", "original", 123)

    def test_newer_release_preserves_history_and_rejects_rollback(self):
        old, _ = PUBLISH.feed_with_item(None, "0.2.5", "old.zip", "old", 11)
        new, _ = PUBLISH.feed_with_item(old, "0.2.6", "new.zip", "new", 12)
        self.assertEqual(len(ET.fromstring(new).findall("channel/item")), 2)
        with self.assertRaisesRegex(ValueError, "older update"):
            PUBLISH.feed_with_item(new, "0.2.4", "rollback.zip", "x", 13)

    def test_conflicting_same_version_and_foreign_feed_fail_closed(self):
        feed, _ = PUBLISH.feed_with_item(None, "0.2.5", "app.zip", "original", 123)
        with self.assertRaisesRegex(ValueError, "conflicts"):
            PUBLISH.feed_with_item(feed, "0.2.5", "app.zip", "changed", 123)
        with self.assertRaisesRegex(ValueError, "another host"):
            PUBLISH.feed_with_item(
                feed.replace(PUBLISH.BASE.encode(), b"other.example"),
                "0.2.6", "next.zip", "x", 124)
        with self.assertRaisesRegex(ValueError, "DTD"):
            PUBLISH.feed_with_item(b"<!DOCTYPE rss>" + feed,
                                   "0.2.6", "next.zip", "x", 124)


if __name__ == "__main__":
    unittest.main()
