"""Loopback TLS fixtures for testing rejected-certificate handling."""

from __future__ import annotations

from datetime import datetime, timezone
import pathlib, socket, socketserver, ssl, subprocess, tempfile, threading

_VALID_KINDS = frozenset({"expired", "wrong_identity", "wrong_dns", "untrusted_intermediate"})
_CERT_ALERT_REASONS = frozenset({
    "SSLV3_ALERT_BAD_CERTIFICATE", "SSLV3_ALERT_UNSUPPORTED_CERTIFICATE",
    "SSLV3_ALERT_CERTIFICATE_REVOKED", "SSLV3_ALERT_CERTIFICATE_EXPIRED",
    "SSLV3_ALERT_CERTIFICATE_UNKNOWN", "TLSV1_ALERT_UNKNOWN_CA",
})
_OPENSSL_TIMEOUT_S = 10
_HANDSHAKE_TIMEOUT_S = 2.0
_POST_TLS_READ_TIMEOUT_S = 0.5


class _TLSHandler(socketserver.BaseRequestHandler):
    def handle(self) -> None:
        assert isinstance(self.server, _TLSServer)
        self.server.owner._handle_conn(self.request, self.server.ssl_ctx)


class _TLSServer(socketserver.ThreadingTCPServer):
    allow_reuse_address, daemon_threads, block_on_close, request_queue_size = True, False, True, 16

    def __init__(self, addr: tuple[str, int], owner: RejectedTLS, ssl_ctx: ssl.SSLContext) -> None:
        self.owner, self.ssl_ctx = owner, ssl_ctx
        super().__init__(addr, _TLSHandler)


class RejectedTLS:
    """Ephemeral loopback TLS server presenting a rejected self-signed certificate."""

    def __init__(self, root: pathlib.Path, kind: str) -> None:
        if kind not in _VALID_KINDS:
            raise ValueError(f"unsupported RejectedTLS kind: {kind!r}")
        self._root, self.kind = pathlib.Path(root), kind
        self._tmpdir: tempfile.TemporaryDirectory[str] | None = None
        self._server: _TLSServer | None = None
        self._serve_thread: threading.Thread | None = None
        self._lock = threading.Lock()
        self._rejected = self._unexpected_success = self._plaintext_commands = self._post_tls_commands = 0
        self._unexpected_failures: dict[str, int] = {}

    @property
    def port(self) -> int:
        if self._server is None:
            raise RuntimeError("RejectedTLS server is not started")
        return int(self._server.server_address[1])

    def __enter__(self) -> RejectedTLS:
        try:
            self._root.mkdir(parents=True, exist_ok=True)
            self._tmpdir = tempfile.TemporaryDirectory(dir=self._root, prefix=f"rejected-tls-{self.kind}-")
            cert_path, key_path = self._generate_cert(pathlib.Path(self._tmpdir.name))
            self._validate_cert(cert_path)
            ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            ctx.load_cert_chain(certfile=str(cert_path), keyfile=str(key_path))
            self._server = _TLSServer(("127.0.0.1", 0), self, ctx)
            self._serve_thread = threading.Thread(
                target=self._server.serve_forever, kwargs={"poll_interval": 0.1},
                name=f"rejected-tls-{self.kind}", daemon=False,
            )
            self._serve_thread.start()
            return self
        except Exception:
            self._cleanup()
            raise

    def __exit__(self, exc_type: object, exc: object, tb: object) -> None:
        self._cleanup()

    def stop(self) -> None:
        """Stop the server and wait for all non-daemon handlers to quiesce."""
        server, self._server = self._server, None
        thread, self._serve_thread = self._serve_thread, None
        if server is not None:
            server.shutdown()
            server.server_close()
        if thread is not None:
            thread.join(timeout=5.0)

    def verify(self) -> int:
        """Assert >=1 TLS cert alert rejection and zero successes, plaintext, or errors."""
        self.stop()
        with self._lock:
            assert not self._unexpected_failures, f"unexpected TLS handler failures for {self.kind}: {dict(self._unexpected_failures)}"
            assert self._unexpected_success == 0, f"unexpected TLS handshake success ({self._unexpected_success}) for {self.kind}"
            assert self._plaintext_commands == 0, f"unexpected plaintext commands ({self._plaintext_commands}) for {self.kind}"
            assert self._post_tls_commands == 0, f"unexpected post-TLS commands ({self._post_tls_commands}) for {self.kind}"
            assert self._rejected >= 1, f"expected >=1 TLS rejection for {self.kind}, got {self._rejected}"
            return self._rejected

    def _cleanup(self) -> None:
        self.stop()
        if self._tmpdir is not None:
            self._tmpdir.cleanup()
            self._tmpdir = None

    def _record_failure(self, reason: str) -> None:
        with self._lock:
            self._unexpected_failures[reason] = self._unexpected_failures.get(reason, 0) + 1

    def _handle_conn(self, conn: socket.socket, ctx: ssl.SSLContext) -> None:
        try:
            conn.settimeout(_HANDSHAKE_TIMEOUT_S)
            try:
                peek = conn.recv(5, socket.MSG_PEEK)
            except (TimeoutError, OSError) as exc:
                return self._record_failure("peek_timeout" if isinstance(exc, TimeoutError) else f"peek_oserror:{exc.errno or 'unknown'}")
            if not peek:
                return self._record_failure("peek_eof")
            if peek[0] != 0x16:
                with self._lock:
                    self._plaintext_commands += 1
                return
            try:
                tls_conn = ctx.wrap_socket(conn, server_side=True)
            except ssl.SSLError as exc:
                reason = exc.reason or "UNKNOWN"
                if reason in _CERT_ALERT_REASONS:
                    with self._lock:
                        self._rejected += 1
                else:
                    self._record_failure(f"ssl:{reason}")
                return
            except (TimeoutError, OSError) as exc:
                return self._record_failure("handshake_timeout" if isinstance(exc, TimeoutError) else f"handshake_oserror:{exc.errno or 'unknown'}")
            with tls_conn:
                with self._lock:
                    self._unexpected_success += 1
                tls_conn.settimeout(_POST_TLS_READ_TIMEOUT_S)
                try:
                    if tls_conn.recv(4096):
                        with self._lock:
                            self._post_tls_commands += 1
                except (ssl.SSLError, OSError, TimeoutError):
                    pass
        except Exception as exc:
            self._record_failure(f"handler:{type(exc).__name__}")

    def _generate_cert(self, workdir: pathlib.Path) -> tuple[pathlib.Path, pathlib.Path]:
        if self.kind == "untrusted_intermediate":
            return self._generate_intermediate_chain(workdir)
        key_path, cert_path = workdir / "key.pem", workdir / "cert.pem"
        if self.kind == "wrong_dns":
            self._run_openssl([
                "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", str(key_path),
                "-out", str(cert_path), "-subj", "/CN=wrong.nntp.invalid",
                "-addext", "subjectAltName=DNS:wrong.nntp.invalid", "-days", "2",
            ])
            return cert_path, key_path
        if self.kind == "expired":
            return self._generate_expired_cert(workdir)
        ip = "127.0.0.2"
        self._run_openssl([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", str(key_path),
            "-out", str(cert_path), "-subj", f"/CN={ip}", "-addext", f"subjectAltName=IP:{ip}", "-days", "2",
        ])
        return cert_path, key_path

    def _generate_expired_cert(self, workdir: pathlib.Path) -> tuple[pathlib.Path, pathlib.Path]:
        key_path, cert_path = workdir / "key.pem", workdir / "cert.pem"
        try:
            self._run_openssl([
                "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", str(key_path),
                "-out", str(cert_path), "-subj", "/CN=127.0.0.1",
                "-addext", "subjectAltName=IP:127.0.0.1",
                "-not_before", "20200101000000Z", "-not_after", "20200102000000Z",
            ])
            return cert_path, key_path
        except subprocess.CalledProcessError:
            return self._generate_expired_cert_ca(workdir)

    def _generate_expired_cert_ca(self, workdir: pathlib.Path) -> tuple[pathlib.Path, pathlib.Path]:
        key_path, csr_path, cert_path = workdir / "key.pem", workdir / "req.csr", workdir / "cert.pem"
        certs_dir = workdir / "certs"
        certs_dir.mkdir(exist_ok=True)
        index_path = workdir / "index.txt"
        index_path.write_text("")
        serial_path = workdir / "serial"
        serial_path.write_text("01\n")
        ca_cfg = workdir / "ca.cnf"
        ca_cfg.write_text(
            "[ca]\n"
            "default_ca = fixture_ca\n"
            "[fixture_ca]\n"
            f"dir = {workdir}\n"
            f"database = {index_path}\n"
            f"serial = {serial_path}\n"
            f"new_certs_dir = {certs_dir}\n"
            "default_md = sha256\n"
            "policy = policy_any\n"
            "x509_extensions = v3_leaf\n"
            "[policy_any]\n"
            "commonName = supplied\n"
            "[v3_leaf]\n"
            "subjectAltName = IP:127.0.0.1\n"
        )
        self._run_openssl([
            "req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", str(key_path),
            "-out", str(csr_path), "-subj", "/CN=127.0.0.1",
        ])
        self._run_openssl([
            "ca", "-batch", "-notext", "-selfsign", "-config", str(ca_cfg),
            "-keyfile", str(key_path), "-in", str(csr_path), "-out", str(cert_path),
            "-startdate", "20200101000000Z", "-enddate", "20200102000000Z",
        ])
        return cert_path, key_path

    def _generate_intermediate_chain(self, workdir: pathlib.Path) -> tuple[pathlib.Path, pathlib.Path]:
        root_key, root_cert = workdir / "root.key", workdir / "root.pem"
        inter_key, inter_csr, inter_cert = workdir / "inter.key", workdir / "inter.csr", workdir / "inter.pem"
        leaf_key, leaf_csr, leaf_cert = workdir / "leaf.key", workdir / "leaf.csr", workdir / "leaf.pem"
        inter_ext = workdir / "inter.ext"
        leaf_ext = workdir / "leaf.ext"
        chain_cert = workdir / "chain.pem"

        inter_ext.write_text("basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n")
        leaf_ext.write_text(
            "basicConstraints=critical,CA:FALSE\n"
            "extendedKeyUsage=serverAuth\n"
            "subjectAltName=IP:127.0.0.1,DNS:localhost\n"
        )
        self._run_openssl([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", str(root_key),
            "-out", str(root_cert), "-subj", "/CN=monarr-fixture-root-ca",
            "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign", "-days", "2",
        ])
        self._run_openssl([
            "req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", str(inter_key),
            "-out", str(inter_csr), "-subj", "/CN=monarr-fixture-inter-ca",
        ])
        self._run_openssl([
            "x509", "-req", "-in", str(inter_csr), "-CA", str(root_cert), "-CAkey", str(root_key),
            "-CAcreateserial", "-out", str(inter_cert), "-days", "2", "-extfile", str(inter_ext),
        ])
        self._run_openssl([
            "req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", str(leaf_key),
            "-out", str(leaf_csr), "-subj", "/CN=127.0.0.1",
        ])
        self._run_openssl([
            "x509", "-req", "-in", str(leaf_csr), "-CA", str(inter_cert), "-CAkey", str(inter_key),
            "-CAcreateserial", "-out", str(leaf_cert), "-days", "2", "-extfile", str(leaf_ext),
        ])
        chain_cert.write_text(leaf_cert.read_text() + inter_cert.read_text())
        return chain_cert, leaf_key

    def _validate_cert(self, cert_path: pathlib.Path) -> None:
        out = self._run_openssl(["x509", "-in", str(cert_path), "-noout", "-dates", "-ext", "subjectAltName"])
        dates = {
            k: datetime.strptime(v.strip().removesuffix(" GMT"), "%b %d %H:%M:%S %Y").replace(tzinfo=timezone.utc)
            for line in out.splitlines() if "=" in line for k, v in [line.split("=", 1)] if k in ("notBefore", "notAfter")
        }
        if "notBefore" not in dates or "notAfter" not in dates:
            raise ValueError("generated certificate missing validity dates")
        now = datetime.now(timezone.utc)
        if self.kind == "expired":
            if dates["notAfter"] >= now:
                raise ValueError(f"expected expired cert, got notAfter={dates['notAfter']}")
            if "IP Address:127.0.0.1" not in out or "IP Address:127.0.0.2" in out:
                raise ValueError("expired cert missing expected 127.0.0.1 IP SAN")
        elif self.kind == "wrong_identity":
            if not (dates["notBefore"] <= now < dates["notAfter"]):
                raise ValueError(f"expected valid cert, got {dates['notBefore']}..{dates['notAfter']}")
            if "IP Address:127.0.0.2" not in out or "IP Address:127.0.0.1" in out:
                raise ValueError("wrong_identity cert missing expected 127.0.0.2 IP SAN")
        elif self.kind == "wrong_dns":
            if not (dates["notBefore"] <= now < dates["notAfter"]):
                raise ValueError(f"expected valid cert, got {dates['notBefore']}..{dates['notAfter']}")
            if "DNS:wrong.nntp.invalid" not in out or "IP Address:127.0.0.1" in out or "DNS:localhost" in out:
                raise ValueError("wrong_dns cert missing expected DNS:wrong.nntp.invalid SAN")
        elif self.kind == "untrusted_intermediate":
            if not (dates["notBefore"] <= now < dates["notAfter"]):
                raise ValueError(f"expected valid cert, got {dates['notBefore']}..{dates['notAfter']}")
            if "IP Address:127.0.0.1" not in out or "DNS:localhost" not in out:
                raise ValueError("untrusted_intermediate leaf missing expected SANs")
            workdir = cert_path.parent
            self._run_openssl([
                "verify", "-CAfile", str(workdir / "root.pem"),
                "-untrusted", str(workdir / "inter.pem"), str(workdir / "leaf.pem"),
            ])

    def _run_openssl(self, args: list[str]) -> str:
        return subprocess.run(
            ["openssl", *args], shell=False, check=True, capture_output=True, text=True, timeout=_OPENSSL_TIMEOUT_S
        ).stdout


def _self_test() -> None:
    with tempfile.TemporaryDirectory(prefix="mnp-tls-selftest-") as tmp:
        root = pathlib.Path(tmp)
        for kind in sorted(_VALID_KINDS):
            with RejectedTLS(root, kind) as srv:
                ctx = ssl.create_default_context()
                server_hostname = "localhost" if kind == "wrong_dns" else "127.0.0.1"
                try:
                    with socket.create_connection(("127.0.0.1", srv.port), timeout=2.0) as sock:
                        with ctx.wrap_socket(sock, server_hostname=server_hostname):
                            raise AssertionError(f"TLS unexpectedly succeeded for {kind}")
                except ssl.SSLError:
                    pass
                rejected = srv.verify()
                assert rejected >= 1, f"expected rejection for {kind}, got {rejected}"
        # Directly exercise the OpenSSL 3.0 `ca -selfsign` fallback path too.
        ca_dir = root / "expired-ca-fallback"
        ca_dir.mkdir()
        fallback = RejectedTLS(root, "expired")
        ca_cert, _ = fallback._generate_expired_cert_ca(ca_dir)
        fallback._validate_cert(ca_cert)
        print("PASS native_provider_tls self-test (4/4 TLS fixtures + OpenSSL 3.0 ca fallback)", flush=True)


if __name__ == "__main__":
    import sys

    if len(sys.argv) == 2 and sys.argv[1] == "--self-test":
        _self_test()
    else:
        raise SystemExit("usage: python3 scripts/native_provider_tls.py --self-test")
