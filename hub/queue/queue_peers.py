"""Peers of the shared queue (hub/SHARED_QUEUE.md): other Druckwerk installs that may send jobs through the plates repo."""
import os
import re
import threading
import time

from queue_engine import NotFound
from queue_registry import read_json, write_json
from shared_queue import PEER_ID, new_secret


class Peers:
    def __init__(self, data_dir, clock=time.time):
        self.path, self.clock, self.lock = os.path.join(data_dir, "peers.json"), clock, threading.RLock()
        self.items = read_json(self.path, [])

    def add(self, name):
        name = str(name or "").strip()
        peer = re.sub(r"[^a-z0-9]+", "-", name.lower()).strip("-")[:32].strip("-")
        if not 0 < len(name) <= 40 or not PEER_ID.fullmatch(peer):
            raise ValueError("name must be 1 to 40 characters with a letter or digit in it")
        with self.lock:
            if self.get(peer):
                raise ValueError("a peer with this name exists")
            item = {"peer": peer, "name": name, "secret": new_secret(), "created_at": int(self.clock())}
            self.items.append(item)
            write_json(self.path, self.items)
        return dict(item)

    def get(self, peer):
        return next((p for p in list(self.items) if p["peer"] == peer), None)

    def remove(self, peer):
        with self.lock:
            if not self.get(peer):
                raise NotFound("no such peer")
            self.items = [p for p in self.items if p["peer"] != peer]
            write_json(self.path, self.items)
