# ferrite_db against mongod, same documents and clients, over TCP.
# python3 -m venv venv && venv/bin/pip install pymongo
# venv/bin/python bench/compare.py [data dir, default ~/.cache/ferrite-bench]
# The data dir must be on a real disk, /tmp is tmpfs and fsync there is free.
import json
import multiprocessing
import os
import random
import shutil
import socket
import subprocess
import sys
import time

from pymongo import MongoClient, WriteConcern

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
FERRITE = os.path.join(ROOT, "target", "release", "ferrite_db")
BASE = sys.argv[1] if len(sys.argv) > 1 else os.path.expanduser("~/.cache/ferrite-bench")
FERRITE_PORT = 7899
MONGO_PORT = 27018
CITIES = ["Oslo", "Lima", "Kyiv", "Pune", "Cork", "Graz", "Riga", "Baku", "Lyon", "Nuuk"]
ctx = multiprocessing.get_context("fork")


def doc(n):
	return {"n": n, "name": f"user{n}", "age": n % 80, "city": CITIES[n % 10], "active": n % 2 == 0}


class Ferrite:
	def __init__(self, collection):
		self.s = socket.create_connection(("127.0.0.1", FERRITE_PORT))
		self.s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
		self.r = self.s.makefile("rb")
		self.c = collection

	def call(self, cmd, **rest):
		self.s.sendall((json.dumps({"cmd": cmd, "collection": self.c, **rest}) + "\n").encode())
		reply = json.loads(self.r.readline())
		assert reply["ok"], reply
		return reply

	def insert(self, d):
		self.call("insert", doc=d)

	def get(self, id):
		self.call("get", id=id)

	def find(self, filter, limit=None):
		extra = {} if limit is None else {"limit": limit}
		return self.call("find", filter=filter, **extra)["docs"]

	def update(self, filter):
		self.call("update", filter=filter, update={"$inc": {"age": 1}})

	def count(self, filter):
		self.call("count", filter=filter)

	def index(self, field):
		self.call("createIndex", field=field)

	def ids(self):
		return [d["_id"] for d in self.find({})]


class Mongo:
	def __init__(self, collection, durable=False):
		wc = WriteConcern(w=1, j=True) if durable else WriteConcern(w=1)
		self.c = MongoClient(port=MONGO_PORT).bench.get_collection(collection, write_concern=wc)

	def insert(self, d):
		self.c.insert_one(dict(d))

	def get(self, id):
		self.c.find_one({"_id": id})

	def find(self, filter, limit=None):
		return list(self.c.find(filter).limit(limit or 0))

	def update(self, filter):
		self.c.update_one(filter, {"$inc": {"age": 1}})

	def count(self, filter):
		self.c.count_documents(filter)

	def index(self, field):
		self.c.create_index(field)

	def ids(self):
		return [d["_id"] for d in self.c.find({}, {"_id": 1})]


def worker(make, op, w, per, barrier, out):
	client = make()
	rng = random.Random(w)
	barrier.wait()
	start = time.time()
	for i in range(per):
		op(client, w, per, i, rng)
	out.put((start, time.time()))


def run(make, op, clients, total):
	per = total // clients
	barrier = ctx.Barrier(clients)
	out = ctx.Queue()
	procs = [ctx.Process(target=worker, args=(make, op, w, per, barrier, out)) for w in range(clients)]
	for p in procs:
		p.start()
	spans = [out.get() for _ in procs]
	for p in procs:
		p.join()
	return per * clients / (max(e for _, e in spans) - min(s for s, _ in spans))


def rss(pid):
	with open(f"/proc/{pid}/status") as f:
		for line in f:
			if line.startswith("VmRSS"):
				return int(line.split()[1]) / 1024


def wait_for_port(port):
	for _ in range(100):
		try:
			socket.create_connection(("127.0.0.1", port)).close()
			return
		except OSError:
			time.sleep(0.1)
	raise RuntimeError(f"nothing on port {port}")


def start_ferrite(sync):
	d = os.path.join(BASE, "ferrite")
	shutil.rmtree(d, ignore_errors=True)
	os.makedirs(d)
	env = {**os.environ, "FERRITE_LOG": os.path.join(d, "ferrite.log")}
	args = [FERRITE, f"127.0.0.1:{FERRITE_PORT}"] + ([sync] if sync else [])
	p = subprocess.Popen(args, env=env, stdout=subprocess.DEVNULL)
	wait_for_port(FERRITE_PORT)
	return p


def stop(p):
	p.terminate()
	p.wait()


def insert_op(client, w, per, i, rng):
	client.insert(doc(w * per + i))


def get_op(ids):
	return lambda client, w, per, i, rng: client.get(rng.choice(ids))


def point_op(client, w, per, i, rng):
	client.find({"n": rng.randrange(100000)})


def range_op(client, w, per, i, rng):
	client.find({"n": {"$gte": rng.randrange(99000)}}, 100)


def update_op(client, w, per, i, rng):
	client.update({"n": rng.randrange(100000)})


def scan_op(client, w, per, i, rng):
	client.find({"name": f"user{rng.randrange(100000)}"})


def count_op(client, w, per, i, rng):
	client.count({"city": "Oslo"})


def main():
	os.makedirs(BASE, exist_ok=True)
	mongod_dir = os.path.join(BASE, "mongod")
	shutil.rmtree(mongod_dir, ignore_errors=True)
	os.makedirs(mongod_dir)
	mongod = subprocess.Popen(
		["mongod", "--dbpath", mongod_dir, "--port", str(MONGO_PORT), "--bind_ip", "127.0.0.1"],
		stdout=subprocess.DEVNULL,
	)
	wait_for_port(MONGO_PORT)
	MongoClient(port=MONGO_PORT).drop_database("bench")

	rows = []
	try:
		ferrite = start_ferrite(None)
		mem = {}
		for name, factory, proc in [
			("ferrite", lambda c: (lambda: Ferrite(c)), ferrite),
			("mongod", lambda c: (lambda: Mongo(c)), mongod),
		]:
			make = factory
			speeds = {}
			speeds["insert, 8 clients, 100k docs"] = run(make("u"), insert_op, 8, 100000)
			mem[name] = rss(proc.pid)
			speeds["insert, 1 client, 20k docs"] = run(make("i1"), insert_op, 1, 20000)
			speeds["insert, 32 clients, 20k docs"] = run(make("i32"), insert_op, 32, 20000)
			t = time.time()
			make("u")().index("n")
			speeds["createIndex on 100k docs (ms)"] = (time.time() - t) * 1000
			ids = make("u")().ids()
			speeds["get by _id, 8 clients"] = run(make("u"), get_op(ids), 8, 160000)
			speeds["find n = x (indexed), 8 clients"] = run(make("u"), point_op, 8, 80000)
			speeds["find n >= x, 100 docs, 8 clients"] = run(make("u"), range_op, 8, 8000)
			speeds["update $inc by n, 8 clients"] = run(make("u"), update_op, 8, 80000)
			speeds["find name = x (scan), 8 clients"] = run(make("u"), scan_op, 8, 400)
			speeds["count city = Oslo (scan), 8 clients"] = run(make("u"), count_op, 8, 400)
			rows.append((name, speeds))
		stop(ferrite)

		durable = {}
		for label, sync in [("fsync every write", "0"), ("group commit", "group")]:
			ferrite = start_ferrite(sync)
			for clients in (1, 8, 32):
				key = f"insert, {clients} clients, 3000 docs"
				durable.setdefault(key, {})[label] = run(lambda: Ferrite("d"), insert_op, clients, 3000)
			stop(ferrite)
		for clients in (1, 8, 32):
			key = f"insert, {clients} clients, 3000 docs"
			durable[key]["mongod j:true"] = run(lambda: Mongo("d", durable=True), insert_op, clients, 3000)
	finally:
		stop(mongod)

	print("\nops/s (createIndex in ms), ferrite default sync (100 ms) against mongod w:1, journal 100 ms\n")
	print("| | ferrite | mongod | ratio |\n|---|---|---|---|")
	for key in rows[0][1]:
		f, m = rows[0][1][key], rows[1][1][key]
		print(f"| {key} | {f:,.0f} | {m:,.0f} | {f / m:.1f}x |")
	print(f"| resident memory after 100k docs (MB) | {mem['ferrite']:.0f} | {mem['mongod']:.0f} | {mem['ferrite'] / mem['mongod']:.2f}x |")
	print("\nops/s, every write acknowledged only once on disk\n")
	print("| | ferrite fsync every write | ferrite group commit | mongod j:true |\n|---|---|---|---|")
	for key, v in durable.items():
		print(f"| {key} | {v['fsync every write']:,.0f} | {v['group commit']:,.0f} | {v['mongod j:true']:,.0f} |")


if __name__ == "__main__":
	main()
