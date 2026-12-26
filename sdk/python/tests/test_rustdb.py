"""The Python client against a real server.

RUSTDB names the program; without it, target/debug/rustdb is used.
"""

import os
import pathlib
import subprocess
import sys
import tempfile
import threading
import time
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "sdk" / "python"))

import rustdb  # noqa: E402

PROGRAM = os.environ.get("RUSTDB") or str(ROOT / "target" / "debug" / "rustdb")
DATA = ROOT / "crates" / "rustdb-server" / "tests" / "data"
PASSWORD = "a long password"


class Served(unittest.TestCase):
    options = []
    setup = ""

    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        file = os.path.join(self.dir.name, "t.rdb")
        subprocess.run([PROGRAM, "sql", file], input=self.setup, text=True, check=True,
                       stdout=subprocess.DEVNULL)
        self.server = subprocess.Popen(
            [PROGRAM, "serve", file, "--port", "0", *self.options],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        line = self.server.stdout.readline()
        self.port = int(line.split(" on ")[1].split()[0].rsplit(":", 1)[1])

    def tearDown(self):
        self.server.kill()
        self.server.wait()
        self.server.stdout.close()
        self.dir.cleanup()

    def connect(self, **options):
        return rustdb.connect(port=self.port, **options)


class Plain(Served):
    setup = "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT, b BOOLEAN);"

    def test_values_go_there_and_back(self):
        rows = [(-2**63, "'); DROP TABLE t; --", True), (2**63 - 1, "日本 🦀 \0\n?", False),
                (0, "", None), (1, None, None)]
        with self.connect() as db:
            cursor = db.cursor()
            cursor.executemany("INSERT INTO t VALUES (?, ?, ?)", rows)
            self.assertEqual(cursor.rowcount, 4)
            cursor.execute("SELECT * FROM t ORDER BY id")
            self.assertEqual([c[0] for c in cursor.description], ["id", "s", "b"])
            self.assertEqual(cursor.rowcount, 4)
            self.assertEqual(cursor.fetchone(), rows[0])
            self.assertEqual(cursor.fetchmany(2), [rows[2], rows[3]])
            self.assertEqual(cursor.fetchall(), [rows[1]])
            self.assertIsNone(cursor.fetchone())
            self.assertIs(db.execute("SELECT b FROM t WHERE id < 0").fetchone()[0], True)
            self.assertEqual(list(db.execute("SELECT id FROM t WHERE s = ?", ("",))), [(0,)])
            self.assertIn("Scan t", str(db.execute("EXPLAIN SELECT * FROM t").fetchall()))
            many = 20_000
            db.execute("CREATE TABLE big (n INTEGER)")
            for start in range(0, many, 1000):
                marks = ", ".join(["(?)"] * 1000)
                db.execute("INSERT INTO big VALUES " + marks, range(start, start + 1000))
            got = db.execute("SELECT n FROM big ORDER BY n").fetchall()
            self.assertEqual(got, [(n,) for n in range(many)])

    def test_real_json_and_vector(self):
        with self.connect() as db:
            db.execute("CREATE TABLE v (r REAL, j JSON, v VECTOR(2))")
            fact = {"a": [1, 2.5, None, True], "é": "ü"}
            db.execute("INSERT INTO v VALUES (?, ?, ?)", (0.1, fact, [1, -0.5]))
            self.assertEqual(db.execute("SELECT * FROM v").fetchall(), [(0.1, fact, [1.0, -0.5])])
            row = db.execute("SELECT L2_DISTANCE(v, ?) FROM v WHERE r = ?", ([1, 2.5], 0.1))
            self.assertEqual(row.fetchone(), (3.0,))
            for wrong in (float("nan"), float("inf"), {"a": {1, 2}}, [float("nan")]):
                with self.assertRaises(rustdb.DataError):
                    db.execute("INSERT INTO v (j) VALUES (?)", (wrong,))
            db.rollback()
            with self.assertRaises(rustdb.ProgrammingError):
                db.execute("INSERT INTO v (v) VALUES (?)", ([1, 2, 3],))

    def test_transactions(self):
        db, other = self.connect(), self.connect(autocommit=True)
        count = lambda: other.execute("SELECT COUNT(*) FROM t").fetchone()[0]
        db.execute("SELECT * FROM t")
        self.assertFalse(db.in_transaction)
        db.execute("  -- a comment\n insert INTO t VALUES (1, 'a', TRUE)")
        self.assertTrue(db.in_transaction)
        self.assertEqual(count(), 0)
        db.rollback()
        db.execute("INSERT INTO t VALUES (1, 'a', TRUE)")
        db.commit()
        db.commit()
        self.assertEqual(count(), 1)
        other.execute("UPDATE t SET s = 'b'")
        self.assertFalse(other.in_transaction)
        db.execute("DELETE FROM t")
        db.close()  # Without commit.
        deadline = time.time() + 10
        while time.time() < deadline:
            try:
                other.execute("UPDATE t SET s = 'c'")
                break
            except rustdb.OperationalError:
                pass
        self.assertEqual(count(), 1)
        with self.assertRaises(ZeroDivisionError):
            with self.connect() as db:
                db.execute("DELETE FROM t")
                1 / 0
        self.assertEqual(count(), 1)
        with self.connect() as db:
            db.execute("DELETE FROM t")
        self.assertEqual(count(), 0)
        other.close()

    def test_errors(self):
        db = self.connect(autocommit=True)
        db.execute("INSERT INTO t VALUES (1, 'a', TRUE)")
        for sql, values, error, text in [
            ("SELEC", (), rustdb.ProgrammingError, "syntax error at 1:1"),
            ("SELECT * FROM nope", (), rustdb.ProgrammingError, "nope"),
            ("INSERT INTO t VALUES (1, 'b', TRUE)", (), rustdb.IntegrityError, "PRIMARY KEY"),
            ("SELECT ? FROM t", (), rustdb.ProgrammingError, "1 places"),
            ("SELECT ? FROM t", (2**63,), rustdb.DataError, "64 bits"),
            ("SELECT ? FROM t", (b"x",), rustdb.InterfaceError, "bytes"),
            ("SELECT ? FROM t", "x", rustdb.InterfaceError, "tuple"),
        ]:
            with self.subTest(sql=sql, values=values):
                with self.assertRaises(error) as caught:
                    db.execute(sql, values)
                self.assertIn(text, str(caught.exception))
                self.assertIsInstance(caught.exception, rustdb.Error)
        # The connection is as good as before.
        self.assertEqual(db.execute("SELECT COUNT(*) FROM t").fetchone(), (1,))
        with self.assertRaises(rustdb.ProgrammingError):
            db.execute("DELETE FROM t").fetchone()
        db.close()
        db.close()
        with self.assertRaises(rustdb.InterfaceError):
            db.execute("SELECT 1 FROM t")
        with self.assertRaises(rustdb.OperationalError):
            rustdb.connect(port=1, timeout=3)

    def test_cancel_and_a_lost_server(self):
        db = self.connect(autocommit=True)
        db.execute("CREATE TABLE d (n INTEGER)")
        db.execute("INSERT INTO d VALUES (1), (2), (3), (4), (5), (6), (7), (8), (9), (10)")
        slow = "SELECT COUNT(*) FROM d a " + " ".join(f"CROSS JOIN d {x}" for x in "bcefghij")
        threading.Timer(0.5, db.cancel).start()
        with self.assertRaisesRegex(rustdb.OperationalError, "stopped"):
            db.execute(slow)
        self.assertEqual(db.execute("SELECT COUNT(*) FROM d").fetchone(), (10,))
        threading.Timer(0.5, self.server.kill).start()
        with self.assertRaises(rustdb.OperationalError):
            db.execute(slow)
        with self.assertRaises(rustdb.InterfaceError):
            db.execute("SELECT 1 FROM t")


class Users(Served):
    options = ["--tls-cert", str(DATA / "localhost.cert.pem"),
               "--tls-key", str(DATA / "localhost.key.pem")]
    setup = f"CREATE USER ann PASSWORD '{PASSWORD}' ADMIN;"

    def test_logging_in_encrypted(self):
        right = {"host": "localhost", "ca": str(DATA / "localhost.cert.pem")}
        connect = lambda **options: rustdb.connect(port=self.port, **{**right, **options})
        db = connect(user="ann", password=PASSWORD)
        self.assertEqual(db.database, "t.rdb")
        self.assertEqual(db.execute("SHOW USERS").fetchall(), [("ann", True)])
        db.close()
        for options, error in [
            ({"user": "ann", "password": "wrong"}, "wrong user name or password"),
            ({"user": "ann"}, "asks for a password"),
            ({}, "has users"),
            ({"user": "ann", "password": PASSWORD, "ca": str(DATA / "other.cert.pem")},
             "cannot connect"),
            ({"user": "ann", "password": PASSWORD, "ca": None}, "only encrypted"),
        ]:
            with self.subTest(options=options):
                with self.assertRaisesRegex(rustdb.Error, error):
                    connect(**options)


if __name__ == "__main__":
    unittest.main()
