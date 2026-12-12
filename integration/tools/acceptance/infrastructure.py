#!/usr/bin/env python3
"""Dedicated loopback-only PG/Kafka instances for authority acceptance."""
from contextlib import ExitStack
from pathlib import Path
import os
import secrets
import shutil
import socket
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[3]
BASE = ROOT / "integration/.runtime/infrastructure"
PG = Path(os.environ.get("XONE_AUTHORITY_PG_BIN", "/usr/local/opt/postgresql@13/bin"))
KAFKA = Path(os.environ.get(
    "XONE_AUTHORITY_KAFKA_HOME", ROOT / "integration/.runtime/deps/kafka_2.13-3.9.1",
))
KAFKA_JAVA_HOME = os.environ.get(
    "XONE_AUTHORITY_KAFKA_JAVA_HOME",
    "/Library/Java/JavaVirtualMachines/jdk-11.jdk/Contents/Home",
)
KAFKA_IMAGE = os.environ.get("XONE_AUTHORITY_KAFKA_IMAGE", "apache/kafka:3.9.1")
POSTGRES_IMAGE = os.environ.get("XONE_AUTHORITY_POSTGRES_IMAGE", "postgres:16-alpine")
KAFKA_BROKER_HEAP = "-Xms256m -Xmx512m"
KAFKA_TOOL_HEAP = "-Xms32m -Xmx128m"
DEFAULT_TOPICS = (
    "canonical.evm-31337.v1", "canonical.solana-localnet.v1",
    "test.fencing", "test.crash", "test.reorg", "test.router-reorg",
    "test.analytics", "test.fact-crash", "test.abort", "test.invalid-partitions",
)


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def command(args, **kwargs):
    return subprocess.run(
        [str(value) for value in args],
        check=kwargs.pop("check", True),
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        **kwargs,
    ).stdout


class Infrastructure:
    def __init__(self, topics=DEFAULT_TOPICS, kafka_network=None, *, docker_tmpfs=False):
        self.topics = tuple(topics)
        self.kafka_network = kafka_network
        self.docker_tmpfs = docker_tmpfs
        self.kafka = None
        self.kafka_container = None
        self.log = None
        self.pg_started = False
        self.pg_container = None
        self.pulled_images = {}
        self.closed = False
        self.env = dict(
            os.environ,
            JAVA_HOME=KAFKA_JAVA_HOME,
            KAFKA_HEAP_OPTS=KAFKA_BROKER_HEAP,
        )
        self.path = BASE / f"{os.getpid()}-{secrets.token_hex(3)}"
        self.path.mkdir(parents=True)
        self.pgport, self.kafka_port, self.controller_port = port(), port(), port()
        self.env["LOG_DIR"] = tempfile.mkdtemp(prefix="kafka-logs-", dir=self.path)

    def docker(self, args, **kwargs):
        kwargs.setdefault("timeout", 60)
        return command(["docker", *args], **kwargs)

    def image_id(self, image):
        try:
            return self.docker(["image", "inspect", image, "--format", "{{.Id}}"]).strip()
        except subprocess.CalledProcessError as error:
            if "No such image" in error.stdout or "No such object" in error.stdout:
                return None
            raise

    def prepare_image(self, image):
        original = self.image_id(image)
        if original is not None:
            return original
        try:
            self.docker(["pull", image], timeout=180)
        finally:
            pulled = self.image_id(image)
            if pulled is not None:
                self.pulled_images[image] = pulled
        if pulled is None:
            raise RuntimeError(f"Docker pull produced no local image for {image}")
        return pulled

    def remove_pulled_image(self, image, image_id):
        if self.image_id(image) != image_id:
            return
        if not self.docker(["ps", "-aq", "--filter", f"ancestor={image_id}"]).strip():
            self.docker(["image", "rm", image])

    def wait_port(self, number, timeout=45):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            try:
                with socket.create_connection(("127.0.0.1", number), timeout=0.3):
                    return
            except OSError:
                time.sleep(0.1)
        raise RuntimeError(f"isolated service did not open port {number}")

    def start_postgres_docker(self):
        image = self.prepare_image(POSTGRES_IMAGE)
        self.pg_container = f"{self.path.name}-pg"
        # Keep PostgreSQL's private, container-owned files out of the runner's workspace.
        storage = ["-v", "/var/lib/postgresql/data"]
        if self.docker_tmpfs:
            storage = ["--tmpfs", "/var/lib/postgresql/data:rw,size=256m",
                       "--tmpfs", "/var/run/postgresql:rw,size=8m",
                       "--tmpfs", "/tmp:rw,size=16m,mode=1777"]
        self.docker([
            "run", "--pull=never", "--rm", "-d", "--name", self.pg_container,
            "-p", f"127.0.0.1:{self.pgport}:5432",
            "-e", "POSTGRES_USER=xone_test", "-e", "POSTGRES_PASSWORD=xone_test",
            "-e", "POSTGRES_DB=postgres", *storage,
            image,
        ])
        self.wait_port(self.pgport)
        self.dsn = f"postgresql://xone_test:xone_test@127.0.0.1:{self.pgport}/postgres?sslmode=disable"
        self.dsnfile = self.path / "postgres-dsn"
        self.dsnfile.write_text(self.dsn)
        self.dsnfile.chmod(0o600)
        schema = (ROOT / "integration/postgres/schema.sql").read_text()
        deadline = time.monotonic() + 45
        while True:
            try:
                if self.docker_tmpfs:
                    # The image's initialization daemon only serves a Unix
                    # socket. Wait for the final TCP listener before DDL.
                    self.docker([
                        "exec", self.pg_container, "pg_isready", "-h", "127.0.0.1",
                        "-U", "xone_test", "-d", "postgres",
                    ], timeout=5)
                self.docker([
                    "exec", "-i", self.pg_container, "psql", "-U", "xone_test", "-d", "postgres",
                    "-v", "ON_ERROR_STOP=1",
                ], input=schema)
                break
            except subprocess.CalledProcessError:
                if time.monotonic() >= deadline:
                    raise
                time.sleep(0.5)

    def start_kafka_docker(self):
        image = self.prepare_image(KAFKA_IMAGE)
        self.kafka_container = f"{self.path.name}-kafka"
        network = []
        internal = "localhost"
        if self.kafka_network:
            network = ["--network", self.kafka_network, "--network-alias", "recovery-kafka"]
            internal = "recovery-kafka"
        settings = {
            "node.id": 1,
            "process.roles": "broker,controller",
            "controller.quorum.voters": "1@localhost:9093",
            "listener.security.protocol.map": "CONTROLLER:PLAINTEXT,INTERNAL:PLAINTEXT,EXTERNAL:PLAINTEXT",
            "listeners": "CONTROLLER://:9093,INTERNAL://:9092,EXTERNAL://:9094",
            "advertised.listeners": f"INTERNAL://{internal}:9092,EXTERNAL://127.0.0.1:{self.kafka_port}",
            "controller.listener.names": "CONTROLLER",
            "inter.broker.listener.name": "INTERNAL",
            "offsets.topic.replication.factor": 1,
            "num.partitions": 1,
            "transaction.state.log.num.partitions": 1,
            "transaction.state.log.replication.factor": 1,
            "transaction.state.log.min.isr": 1,
            "group.initial.rebalance.delay.ms": 0,
        }
        launch = []
        if self.docker_tmpfs:
            # Avoid the stock entrypoint rewriting configuration in the image
            # overlay. Broker metadata, data, CLI logs and config share one cap.
            settings.update({"log.dirs": "/tmp/kafka-data", "log.segment.bytes": 1048576,
                             "log.index.size.max.bytes": 1048576, "offsets.topic.num.partitions": 1})
            properties = "\n".join(f"{key}={value}" for key, value in settings.items())
            launch = [
                "--entrypoint", "/bin/bash", "--tmpfs", "/tmp:rw,size=256m,mode=1777",
                "-e", "LOG_DIR=/tmp", "-e", f"BROKER_PROPERTIES={properties}", image,
                "-euc", 'cd /opt/kafka; printf "%s\\n" "$BROKER_PROPERTIES" > /tmp/server.properties; '
                'bin/kafka-storage.sh format -t "$(bin/kafka-storage.sh random-uuid)" -c /tmp/server.properties; '
                'exec bin/kafka-server-start.sh /tmp/server.properties',
            ]
        else:
            for key, value in settings.items():
                launch.extend(["-e", f"KAFKA_{key.upper().replace('.', '_')}={value}"])
            launch.append(image)
        self.docker([
            "run", "--pull=never", "--rm", "-d", "--name", self.kafka_container,
            *network,
            "-p", f"127.0.0.1:{self.kafka_port}:9094",
            "-e", f"KAFKA_HEAP_OPTS={KAFKA_BROKER_HEAP}",
            *launch,
        ])
        self.wait_port(self.kafka_port)
        self.broker = f"127.0.0.1:{self.kafka_port}"

    def kafka_command(self, args):
        if self.kafka_container:
            args = list(args)
            for index, value in enumerate(args[:-1]):
                if value == "--bootstrap-server" and args[index + 1] == self.broker:
                    args[index + 1] = "localhost:9092"
            deadline = time.monotonic() + 45
            while True:
                try:
                    return self.docker([
                        "exec", "-e", f"KAFKA_HEAP_OPTS={KAFKA_TOOL_HEAP}",
                        self.kafka_container, "/opt/kafka/bin/" + args[0], *args[1:],
                    ])
                except subprocess.CalledProcessError:
                    if time.monotonic() >= deadline:
                        raise
                    time.sleep(0.5)
        return command(
            [KAFKA / "bin" / args[0], *args[1:]],
            env=dict(self.env, KAFKA_HEAP_OPTS=KAFKA_TOOL_HEAP),
        )

    def start_kafka_native(self):
        config = self.path / "kafka.properties"
        config.write_text(f"""process.roles=broker,controller
node.id=1
controller.quorum.voters=1@127.0.0.1:{self.controller_port}
listeners=PLAINTEXT://127.0.0.1:{self.kafka_port},CONTROLLER://127.0.0.1:{self.controller_port}
advertised.listeners=PLAINTEXT://127.0.0.1:{self.kafka_port}
controller.listener.names=CONTROLLER
listener.security.protocol.map=CONTROLLER:PLAINTEXT,PLAINTEXT:PLAINTEXT
inter.broker.listener.name=PLAINTEXT
log.dirs={self.path}/kafka-data
num.partitions=1
auto.create.topics.enable=false
offsets.topic.replication.factor=1
transaction.state.log.num.partitions=1
offsets.topic.num.partitions=1
transaction.state.log.replication.factor=1
transaction.state.log.min.isr=1
group.initial.rebalance.delay.ms=0
log.retention.hours=1
""")
        cluster = command([KAFKA / "bin/kafka-storage.sh", "random-uuid"], env=self.env).strip()
        command([KAFKA / "bin/kafka-storage.sh", "format", "-t", cluster, "-c", config], env=self.env)
        self.log = open(self.path / "kafka.log", "w")
        self.kafka = subprocess.Popen([str(KAFKA / "bin/kafka-server-start.sh"), str(config)], env=self.env, stdout=self.log, stderr=subprocess.STDOUT)
        self.wait_port(self.kafka_port)
        self.broker = f"127.0.0.1:{self.kafka_port}"

    def start(self):
        if all((PG / name).is_file() for name in ("initdb", "pg_ctl", "psql")):
            command([PG / "initdb", "-D", self.path / "pg", "-U", "xone_test", "-A", "trust", "--no-locale", "-E", "UTF8"])
            options = f"-h 127.0.0.1 -p {self.pgport} -c unix_socket_directories="
            self.pg_started = True
            command([PG / "pg_ctl", "-D", self.path / "pg", "-l", self.path / "postgres.log", "-o", options, "-w", "start"])
            self.dsn = f"postgresql://xone_test@127.0.0.1:{self.pgport}/postgres?sslmode=disable"
            self.dsnfile = self.path / "postgres-dsn"
            self.dsnfile.write_text(self.dsn)
            self.dsnfile.chmod(0o600)
            command([PG / "psql", self.dsn, "-v", "ON_ERROR_STOP=1", "-f", ROOT / "integration/postgres/schema.sql"])
        else:
            self.start_postgres_docker()

        if not self.kafka_network and (KAFKA / "bin/kafka-storage.sh").is_file():
            self.start_kafka_native()
        else:
            self.start_kafka_docker()
        for topic in self.topics:
            partitions = "2" if topic == "test.invalid-partitions" else "1"
            self.kafka_command([
                "kafka-topics.sh", "--bootstrap-server", self.broker,
                "--create", "--if-not-exists", "--topic", topic,
                "--partitions", partitions, "--replication-factor", "1",
            ])
        return self

    def stop_native_kafka(self):
        self.kafka.terminate()
        try:
            self.kafka.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.kafka.kill()
            self.kafka.wait()
        self.kafka = None

    def stop_native_postgres(self):
        data = self.path / "pg"
        if (data / "postmaster.pid").exists():
            command([PG / "pg_ctl", "-D", data, "-m", "immediate", "-w", "stop"])
        self.pg_started = False

    def remove_container(self, name):
        try:
            self.docker(["rm", "-f", "-v", name])
        except subprocess.CalledProcessError:
            # A failed start or --rm may already have removed the container.
            if self.docker(["ps", "-a", "--filter", f"name=^/{name}$", "--quiet"]).strip():
                raise

    def close(self):
        if self.closed:
            return
        with ExitStack() as cleanup:
            for image, image_id in self.pulled_images.items():
                cleanup.callback(self.remove_pulled_image, image, image_id)
            if self.pg_started:
                cleanup.callback(self.stop_native_postgres)
            if self.pg_container:
                cleanup.callback(self.remove_container, self.pg_container)
            if self.kafka_container:
                cleanup.callback(self.remove_container, self.kafka_container)
            if self.log:
                cleanup.callback(self.log.close)
            if self.kafka is not None:
                cleanup.callback(self.stop_native_kafka)
        if self.path.exists():
            shutil.rmtree(self.path)
        self.closed = True

    def __enter__(self):
        try:
            return self.start()
        except BaseException:
            self.close()
            raise

    def __exit__(self, *_args):
        self.close()
