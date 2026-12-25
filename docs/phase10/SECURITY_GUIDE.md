# Serving a Database to Other Computers

**Make users.** On the computer with the file, while no server runs:

```text
rustdb sql shop.rdb
rustdb> CREATE USER root PASSWORD 'choose a long one' ADMIN;
rustdb> CREATE USER ann PASSWORD 'choose another';
rustdb> GRANT SELECT, INSERT ON orders TO ann;
```

A file made before Phase 10 needs `rustdb upgrade shop.rdb` first. Make a backup before.

**Make a certificate**, with the name and address the others use for this computer (here
`dbserver` and 192.168.1.20). `openssl` comes with Git for Windows and with most Linux
systems. One line:

```text
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 365 -keyout key.pem -out cert.pem -subj "/CN=dbserver" -addext "subjectAltName=DNS:dbserver,IP:192.168.1.20" -addext "basicConstraints=critical,CA:FALSE"
```

Keep `key.pem` secret. Give `cert.pem` to everybody who connects, in a way nobody can
change it: it is how they know that they talk to the right server. After 365 days make a new
one.

**Serve:**

```text
rustdb serve shop.rdb --listen 0.0.0.0 --tls-cert cert.pem --tls-key key.pem --audit-log audit.txt
```

The firewall must let port 4747 through. Do not open it to the internet: this version is
made for a network you trust.

**Connect:**

```text
rustdb connect dbserver --ca cert.pem --user ann
```

The password is asked for. Scripts take it from `--password-file FILE` or the environment
variable `RUSTDB_PASSWORD`.

**Lost an administrator's password?** Stop the server and use
`ALTER USER root PASSWORD '...'` in `rustdb sql shop.rdb`: whoever has the file needs no
password. For the same reason, let nobody else read the file, its backups or `key.pem`.
