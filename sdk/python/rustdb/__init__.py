"""RustDB for Python: a DB-API 2.0 client for a RustDB server.

It speaks the network protocol (docs/RUSTDB_PROTOCOL.md) with the standard library alone.
"""

import ipaddress
import json
import math
import re
import socket
import ssl
import struct
import threading

apilevel = "2.0"
threadsafety = 1  # Threads may share the module, not a connection; cancel() excepted.
paramstyle = "qmark"

PROTOCOL_VERSION = 3
DEFAULT_PORT = 4747
_MAX_REPLY = 64 * 1024 * 1024
_MAX_REQUEST = 16 * 1024 * 1024


class Warning(Exception):  # The name is DB-API's.
    pass


class Error(Exception):
    pass


class InterfaceError(Error):
    """The client was used wrongly."""


class DatabaseError(Error):
    pass


class DataError(DatabaseError):
    pass


class OperationalError(DatabaseError):
    """The connection, a lock, a time limit: not the statement's fault."""


class IntegrityError(DatabaseError):
    """A rule of the table was broken."""


class InternalError(DatabaseError):
    pass


class ProgrammingError(DatabaseError):
    """Wrong SQL, an unknown table, or no right to do this."""


class NotSupportedError(DatabaseError):
    pass


# The kinds of errors of the protocol, with the words of the server's own messages.
_ERRORS = {
    1: (OperationalError, "I/O error: "),
    2: (InternalError, "database corrupt: "),
    3: (ProgrammingError, "invalid input: "),
    4: (OperationalError, "database locked: "),
    5: (NotSupportedError, "not implemented yet: "),
    6: (ProgrammingError, "syntax error at "),
    7: (IntegrityError, "constraint violated: "),
    8: (OperationalError, "database busy: "),
    9: (OperationalError, "stopped: "),
    10: (ProgrammingError, "permission denied: "),
    11: (OperationalError, "disconnected: "),
}

_CHANGES = re.compile(r"(?:\s|--[^\n]*(?:\n|$)|;)*(insert|update|delete)\b", re.IGNORECASE)


def connect(host="127.0.0.1", port=DEFAULT_PORT, user=None, password=None, *, ca=None,
            timeout=15.0, autocommit=False):
    """Connects to a server started with `rustdb serve`.

    ca: a PEM file with the server's certificate, or one that signed it: encrypts.
    timeout: seconds for connecting. Statements are limited by the server.
    """
    return Connection(host, port, user, password, ca, timeout, autocommit)


def _put_text(text):
    data = text.encode("utf-8")
    return struct.pack("<I", len(data)) + data


def _put_value(value):
    if value is None:
        return b"\0"
    if value is True:
        return b"\4"
    if value is False:
        return b"\3"
    if isinstance(value, int):
        try:
            return b"\1" + struct.pack("<q", value)
        except struct.error:
            raise DataError(f"{value} does not fit INTEGER (64 bits)") from None
    if isinstance(value, str):
        return b"\2" + _put_text(value)
    if isinstance(value, float):
        if not math.isfinite(value):
            raise DataError(f"{value} does not fit REAL, which holds finite numbers")
        return b"\5" + struct.pack("<d", value)
    if isinstance(value, (dict, list, tuple)):
        # JSON; or a VECTOR, where one is needed and it is a list of numbers.
        try:
            return b"\6" + _put_text(json.dumps(value, allow_nan=False))
        except (TypeError, ValueError) as e:
            raise DataError(f"this cannot be JSON: {e}") from None
    raise InterfaceError(f"a {type(value).__name__} cannot be a value: "
                         "use int, float, str, bool, dict, list or None")


class _Reader:
    """The content of one message."""

    def __init__(self, data):
        self.data = data
        self.at = 0

    def take(self, layout):
        try:
            values = struct.unpack_from(layout, self.data, self.at)
        except struct.error:
            raise OperationalError("a malformed message from the server") from None
        self.at += struct.calcsize(layout)
        return values[0]

    def text(self):
        length = self.take("<I")
        part = self.data[self.at:self.at + length]
        if len(part) != length:
            raise OperationalError("a malformed message from the server")
        self.at += length
        return part.decode("utf-8")

    def value(self):
        kind = self.take("<B")
        if kind == 0:
            return None
        if kind == 1:
            return self.take("<q")
        if kind == 2:
            return self.text()
        if kind in (3, 4):
            return kind == 4
        if kind == 5:
            return self.take("<d")
        if kind == 6:
            return json.loads(self.text())
        if kind == 7:
            return [self.take("<f") for _ in range(self.take("<I"))]
        raise OperationalError(f"the server sent a value of an unknown type ({kind})")


def _is_here(address):
    return ipaddress.ip_address(address.split("%")[0]).is_loopback


class Connection:
    """A session on a server. Make it with connect()."""

    Warning = Warning
    Error = Error
    InterfaceError = InterfaceError
    DatabaseError = DatabaseError
    DataError = DataError
    OperationalError = OperationalError
    IntegrityError = IntegrityError
    InternalError = InternalError
    ProgrammingError = ProgrammingError
    NotSupportedError = NotSupportedError

    def __init__(self, host, port, user, password, ca, timeout, autocommit):
        self.autocommit = autocommit
        self.in_transaction = False
        self.server_version = self.database = ""
        self._socket = None
        self._sending = threading.Lock()
        try:
            self._socket = socket.create_connection((host, port), timeout)
            self._socket.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            private = ca is not None or _is_here(self._socket.getpeername()[0])
            if ca is not None:
                context = ssl.create_default_context(cafile=ca)
                context.minimum_version = ssl.TLSVersion.TLSv1_3
                self._socket = context.wrap_socket(self._socket, server_hostname=host)
            self._start(user or "", password, private)
            self._socket.settimeout(None)
        except OSError as e:
            self._drop()
            raise OperationalError(f"cannot connect to {host}:{port}: {e}") from e
        except BaseException:
            self._drop()
            raise

    def _start(self, user, password, private):
        self._send(1, b"RUSTDB" + struct.pack("<H", PROTOCOL_VERSION) + _put_text(user))
        while True:
            kind, content = self._receive()
            if kind == 64:
                content.take("<H")
                self.server_version = content.text()
                self.database = content.text()
                return
            if kind == 65:
                if password is None:
                    raise ProgrammingError("the server asks for a password")
                if not private:
                    raise InterfaceError(
                        "a password is not sent to another computer unencrypted: give ca")
                self._send(2, _put_text(password))
            elif kind == 72:
                raise self._failure(content)
            else:
                raise OperationalError("the other side does not speak RustDB's protocol")

    # ----- messages

    def _open(self):
        if self._socket is None:
            raise InterfaceError("the connection is closed")
        return self._socket

    def _drop(self):
        if self._socket is not None:
            self._socket.close()
            self._socket = None
        self.in_transaction = False

    def _send(self, kind, content=b""):
        with self._sending:
            self._open().sendall(struct.pack("<IB", len(content) + 1, kind) + content)

    def _read(self, count):
        data = bytearray()
        while len(data) < count:
            part = self._open().recv(min(count - len(data), 1 << 20))
            if not part:
                raise OperationalError("the server closed the connection")
            data += part
        return bytes(data)

    def _receive(self):
        length = struct.unpack("<I", self._read(4))[0]
        if not 1 <= length <= _MAX_REPLY:
            raise OperationalError("the other side does not speak RustDB's protocol")
        data = self._read(length)
        content = _Reader(data[1:])
        if data[0] == 75:
            raise OperationalError(content.text())
        return data[0], content

    @staticmethod
    def _failure(content):
        kind = content.take("<B")
        error, words = _ERRORS.get(kind, (DatabaseError, ""))
        return error(words + content.text())

    def _run(self, sql, values=()):
        """Runs statements; returns the last one's columns, rows and number of changes."""
        content = _put_text(sql) + struct.pack("<I", len(values))
        content += b"".join(map(_put_value, values))
        if len(content) > _MAX_REQUEST:
            raise DataError("the statement and its values are longer than 16 MB")
        columns, rows, changed, error = None, [], -1, None
        try:
            self._send(7, content)
            while True:
                kind, content = self._receive()
                if kind == 73:
                    self.in_transaction = content.take("<B") == 1
                    break
                if kind == 66:
                    columns = [content.text() for _ in range(content.take("<I"))]
                    rows, changed = [], -1
                elif kind == 67:
                    for _ in range(content.take("<I")):
                        rows.append(tuple(content.value() for _ in range(content.take("<I"))))
                elif kind == 68:
                    changed = len(rows)
                elif kind == 69:
                    columns, rows, changed = None, [], content.take("<Q")
                elif kind == 70:
                    columns, rows, changed = None, [], -1
                elif kind == 71:
                    columns = ["plan"]
                    rows = [(line,) for line in content.text().splitlines()]
                    changed = len(rows)
                elif kind == 72:
                    error = self._failure(content)
                else:
                    raise OperationalError(f"the server sent an unexpected message ({kind})")
        except OSError as e:
            self._drop()
            raise OperationalError(f"the connection broke: {e}") from e
        except BaseException:
            # Half an answer was read (Ctrl+C, for example): the rest would be taken for
            # the next one's.
            self._drop()
            raise
        if error:
            raise error
        return columns, rows, changed

    # ----- DB-API

    def cursor(self):
        self._open()
        return Cursor(self)

    def execute(self, sql, values=()):
        """A new cursor that has run the statement."""
        return self.cursor().execute(sql, values)

    def commit(self):
        self._open()
        if self.in_transaction:
            self._run("COMMIT")

    def rollback(self):
        self._open()
        if self.in_transaction:
            self._run("ROLLBACK")

    def cancel(self):
        """Stops the running statement, from another thread."""
        try:
            self._send(4)
        except (OSError, InterfaceError):
            pass  # If the connection is gone, so is the statement.

    def close(self):
        """Closes the connection. An open transaction is rolled back."""
        if self._socket is not None:
            try:
                self._send(6)
            except OSError:
                pass
            self._drop()

    def __enter__(self):
        return self

    def __exit__(self, kind, error, trace):
        try:
            if self._socket is not None and kind is None:
                self.commit()
        finally:
            self.close()

    def __del__(self):
        if getattr(self, "_socket", None) is not None:
            self.close()


class Cursor:
    arraysize = 1

    def __init__(self, connection):
        self.connection = connection
        self.description = None
        self.rowcount = -1
        self._rows = []
        self._next = 0
        self._closed = False

    def _use(self):
        if self._closed:
            raise InterfaceError("the cursor is closed")
        self.connection._open()

    def execute(self, sql, values=()):
        self._use()
        if isinstance(values, (str, bytes)):
            raise InterfaceError("values must be a list or a tuple, as in (name,)")
        self.description, self.rowcount, self._rows, self._next = None, -1, [], 0
        db = self.connection
        if not db.autocommit and not db.in_transaction and _CHANGES.match(sql):
            db._run("BEGIN")
        columns, self._rows, self.rowcount = db._run(sql, tuple(values))
        if columns is not None:
            self.description = [(name, None, None, None, None, None, None) for name in columns]
        return self

    def executemany(self, sql, many):
        total = 0
        for values in many:
            self.execute(sql, values)
            if self.description is not None:
                raise ProgrammingError("executemany is for statements that change rows")
            total += max(self.rowcount, 0)
        self.rowcount = total
        return self

    def fetchmany(self, size=None):
        self._use()
        if self.description is None:
            raise ProgrammingError("the last statement gave no rows")
        end = self._next + (self.arraysize if size is None else size)
        rows = self._rows[self._next:end]
        self._next += len(rows)
        return rows

    def fetchone(self):
        rows = self.fetchmany(1)
        return rows[0] if rows else None

    def fetchall(self):
        return self.fetchmany(len(self._rows))

    def __iter__(self):
        return iter(self.fetchone, None)

    def close(self):
        self._closed = True
        self._rows = []

    def setinputsizes(self, sizes):
        pass

    def setoutputsize(self, size, column=None):
        pass
