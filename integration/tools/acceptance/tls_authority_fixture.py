#!/usr/bin/env python3
"""Private PostgreSQL and Kafka mTLS infrastructure for process acceptance."""

import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import secrets
import socket
import ssl
import struct
import subprocess
import tempfile
import time
from urllib.parse import urlencode

from infrastructure import BASE, KAFKA_IMAGE, POSTGRES_IMAGE, ROOT, port


CHAINS = {'go': 'evm:31337', 'rust': 'solana:mainnet-beta'}
TOPICS = {'go': 'canonical.evm-31337.v1', 'rust': 'canonical.solana-mainnet.v1'}
PG_ROLES = {role: 'xone_' + role for role in CHAINS}


def run(args, *, data=None, timeout=45, check=True):
    return subprocess.run(args, input=data, text=True, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, timeout=timeout, check=check)


def private_file(path, data):
    path.touch(mode=0o600, exist_ok=False)
    path.write_text(data)
    return path


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


class TLSAuthorityFixture:
    def __init__(self, *, owner_http_tls=False, router_peer_tls=False, parser_standby=False):
        self.owner_http_tls = owner_http_tls
        self.router_peer_tls = router_peer_tls
        self.parser_standby = parser_standby

    def __enter__(self):
        with ExitStack() as startup:
            BASE.mkdir(parents=True, exist_ok=True)
            self.directory = Path(startup.enter_context(tempfile.TemporaryDirectory(prefix='xone-tls-', dir=BASE)))
            if self.owner_http_tls:
                self.http_directory = Path(startup.enter_context(
                    tempfile.TemporaryDirectory(prefix='xone-owner-http-tls-', dir=BASE)))
            if self.router_peer_tls:
                self.peer_directory = Path(startup.enter_context(
                    tempfile.TemporaryDirectory(prefix='xone-router-peer-tls-', dir=BASE)))
            self.pg_port, self.kafka_port = port(), port()
            while self.kafka_port in (self.pg_port, 9093):
                self.kafka_port = port()
            self.broker = f'localhost:{self.kafka_port}'
            label = 'xone-tls-' + secrets.token_hex(5)
            self.pg, self.kafka = label + '-pg', label + '-kafka'
            self._certificates()
            self._start_postgres(startup)
            self._start_kafka(startup)
            self._scope = startup.pop_all()
        return self

    def __exit__(self, typ, value, trace):
        self._scope.close()

    def _certificates(self):
        def create_ca(directory, common_name):
            ca, key = directory / 'ca.pem', directory / 'ca.key'
            run(['openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
                 '-subj', '/CN=' + common_name, '-keyout', key, '-out', ca,
                 '-addext', 'basicConstraints=critical,CA:TRUE', '-addext', 'keyUsage=critical,keyCertSign,cRLSign'])
            return ca, key

        ca, ca_key = create_ca(self.directory, 'XONE Local TLS CA')

        def issue(name, cn, usages, san='', *, directory=self.directory, issuer=(ca, ca_key)):
            key, csr = (directory / (name + ext) for ext in ('.key', '.csr'))
            extfile = private_file(directory / (name + '.ext'),
                                   'basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\n'
                                   f'extendedKeyUsage={usages}\n' + san)
            run(['openssl', 'req', '-newkey', 'rsa:2048', '-nodes', '-subj', '/CN=' + cn,
                 '-keyout', key, '-out', csr])
            run(['openssl', 'x509', '-req', '-in', csr, '-CA', issuer[0], '-CAkey', issuer[1], '-CAcreateserial',
                 '-days', '1', '-extfile', extfile, '-out', directory / (name + '.pem')])

        dns_san = 'subjectAltName=DNS:localhost\n'
        issue('pg-server', 'localhost', 'serverAuth', dns_san)
        issue('kafka-server', 'localhost', 'serverAuth,clientAuth', dns_san)
        if self.owner_http_tls:
            issue('go-http', 'localhost', 'serverAuth', dns_san, directory=self.http_directory)
            issue('rust-http', 'localhost', 'serverAuth', dns_san, directory=self.http_directory)
            issue('router-http', 'xone_router_owner_client', 'clientAuth', directory=self.http_directory)
        if self.router_peer_tls:
            peer_issuer = create_ca(self.peer_directory, 'XONE Router Peer TLS CA')
            issue('server', 'localhost', 'serverAuth', dns_san, directory=self.peer_directory, issuer=peer_issuer)
            issue('client', 'xone_router_peer_client', 'clientAuth', directory=self.peer_directory, issuer=peer_issuer)
            peer_issuer[1].unlink()
        for role, name in {**PG_ROLES, 'router': 'xone_router', 'admin': 'fixture_admin',
                           'ungranted': 'fixture_ungranted'}.items():
            issue(role, name, 'clientAuth')
        ca_key.unlink()

    def _container(self, startup, name, image, host_port, internal_port, options, args):
        startup.callback(run, ['docker', 'rm', '-f', name], check=False, timeout=20)
        for command in (
            ['create', '--pull=never', '--name', name, '-p', f'127.0.0.1:{host_port}:{internal_port}',
             *options, image, *args],
            ['cp', self.directory, name + ':/fixture'],
            ['start', name],
        ):
            result = run(['docker', *command], check=False)
            require(result.returncode == 0, f'Docker {command[0]} could not prepare the TLS fixture: '
                    + result.stdout[-500:])

    def _await(self, label, operation, *, timeout, attempt_timeout):
        deadline = time.monotonic() + timeout
        detail = 'deadline elapsed before first probe'
        while (remaining := deadline - time.monotonic()) > 0:
            try:
                last = operation(min(attempt_timeout, remaining))
            except subprocess.TimeoutExpired as exc:
                # A cold broker can outlast one CLI call. Retry only readiness
                # probes, never a topic creation or an ACL change.
                output = exc.stdout or b''
                if isinstance(output, bytes):
                    output = output.decode(errors='replace')
                detail = f'probe timed out after {exc.timeout:.2f}s: {output[-450:]}'
            else:
                if last.returncode == 0:
                    if time.monotonic() <= deadline:
                        return last.stdout
                    detail = 'probe completed after deadline'
                    break
                detail = f'exit {last.returncode}: {last.stdout[-450:]}'
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            time.sleep(min(0.5, remaining))
        raise RuntimeError(f'{label} did not become ready within {timeout}s: {detail}')

    def _start_postgres(self, startup):
        private_file(self.directory / 'pg_hba.conf', 'local all all trust\n'
                     'hostssl postgres xone_go,xone_rust all cert\n')
        self._container(startup, self.pg, POSTGRES_IMAGE, self.pg_port, 5432,
                        ['--entrypoint', '/bin/sh', '--tmpfs', '/var/lib/postgresql/data:rw,size=256m',
                         '-e', 'POSTGRES_HOST_AUTH_METHOD=trust'],
                        ['-euc', 'chmod 0755 /fixture; '
                         'chmod 0644 /fixture/pg_hba.conf /fixture/pg-server.pem /fixture/ca.pem; '
                         'install -o postgres -g postgres -m 600 /fixture/pg-server.key /tmp/pg-server.key; '
                         'exec docker-entrypoint.sh postgres -c ssl=on -c ssl_cert_file=/fixture/pg-server.pem '
                         '-c ssl_key_file=/tmp/pg-server.key -c ssl_ca_file=/fixture/ca.pem '
                         '-c hba_file=/fixture/pg_hba.conf'])
        # The official image starts a temporary Unix-socket server while initializing.
        # A successful TCP connection to SSL is the barrier for its final daemon.
        self._await('PostgreSQL TLS', lambda budget: run(
            ['docker', 'exec', self.pg, 'pg_isready', '-h', '127.0.0.1'], check=False, timeout=budget),
            timeout=45, attempt_timeout=5)
        schema = (ROOT / 'integration/postgres/schema.sql').read_text()
        role_sql = '\n'.join(f'CREATE ROLE {name} LOGIN;' for name in PG_ROLES.values())
        grants = ','.join(PG_ROLES.values())
        role_sql += (f'\nGRANT USAGE ON SCHEMA xone TO {grants};\n'
                     f'GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA xone TO {grants};\n'
                     f'GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA xone TO {grants};\n'
                     f'GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA xone TO {grants};\n')
        run(['docker', 'exec', '-i', self.pg, 'psql', '-U', 'postgres', '-v', 'ON_ERROR_STOP=1'],
            data=schema + '\n' + role_sql)
        for role, name in PG_ROLES.items():
            options = dict(sslmode='verify-full', sslrootcert=str(self.directory / 'ca.pem'),
                           sslcert=str(self.directory / f'{role}.pem'), sslkey=str(self.directory / f'{role}.key'))
            private_file(self.directory / f'{role}.dsn',
                         f'postgresql://{name}@localhost:{self.pg_port}/postgres?' + urlencode(options) + '\n')

    def _pem(self, name):
        return (self.directory / name).read_text().strip().replace('\n', r'\n')

    def _tls_properties(self, role, *, broker=False):
        output = ('ssl.truststore.type=PEM\nssl.keystore.type=PEM\nssl.endpoint.identification.algorithm=https\n'
                  f'ssl.truststore.certificates={self._pem("ca.pem")}\n')
        if role:
            output += (f'ssl.keystore.key={self._pem(role + ".key")}\n'
                       f'ssl.keystore.certificate.chain={self._pem(role + ".pem")}\n')
        return output if broker else 'security.protocol=SSL\n' + output

    def _await_kafka(self):
        self._await('Kafka mutual TLS', lambda budget: self.kafka_cli(
            'kafka-topics', 'admin', ['--list'], check=False, timeout=budget),
            timeout=60, attempt_timeout=30)

    def _start_kafka(self, startup):
        for role in (*CHAINS, 'router', 'admin', 'ungranted'):
            private_file(self.directory / (role + '.properties'), self._tls_properties(role))
        private_file(self.directory / 'server.properties',
                     'process.roles=broker,controller\nnode.id=1\ncontroller.quorum.voters=1@127.0.0.1:9093\n'
                     'controller.listener.names=CONTROLLER\ninter.broker.listener.name=EXTERNAL\n'
                     'listener.security.protocol.map=CONTROLLER:PLAINTEXT,EXTERNAL:SSL\n'
                     f'listeners=CONTROLLER://127.0.0.1:9093,EXTERNAL://0.0.0.0:{self.kafka_port}\n'
                     f'advertised.listeners=EXTERNAL://{self.broker}\n'
                     'listener.name.external.ssl.client.auth=required\n'
                     'authorizer.class.name=org.apache.kafka.metadata.authorizer.StandardAuthorizer\n'
                     'super.users=User:ANONYMOUS;User:CN=fixture_admin;User:CN=localhost\n'
                     'allow.everyone.if.no.acl.found=false\nauto.create.topics.enable=false\n'
                     'offsets.topic.replication.factor=1\ntransaction.state.log.replication.factor=1\n'
                     'transaction.state.log.min.isr=1\ntransaction.state.log.num.partitions=1\n'
                     'group.initial.rebalance.delay.ms=0\nlog.segment.bytes=1048576\nlog.dirs=/tmp/xone-kafka-data\n'
                     + self._tls_properties('kafka-server', broker=True))
        self._container(startup, self.kafka, KAFKA_IMAGE, self.kafka_port, self.kafka_port,
                        ['--entrypoint', '/bin/bash', '--user', '0:0', '--tmpfs', '/tmp:rw,size=224m',
                         '-e', 'KAFKA_HEAP_OPTS=-Xms128m -Xmx512m', '-e', 'LOG_DIR=/tmp'],
                        ['-euc', 'cd /opt/kafka; bin/kafka-storage.sh format -t "$(bin/kafka-storage.sh random-uuid)" '
                         '-c /fixture/server.properties; exec bin/kafka-server-start.sh /fixture/server.properties'])
        self._await_kafka()
        for role, topic in TOPICS.items():
            self.kafka_cli('kafka-topics', 'admin', ['--create', '--topic', topic, '--partitions', '1',
                                                     '--replication-factor', '1'])
            self.acl('xone_' + role, ('Read', 'Write'), ['--topic', topic])
            self.acl('xone_' + role, ('Write',), ['--transactional-id', 'xone.canonical.' + CHAINS[role]])
            self.acl('xone_' + role, ('Read',), ['--group', 'xone-owner-bootstrap-tail'])
            self.acl('xone_router', ('Read',), ['--topic', topic])
        if self.parser_standby:
            self.acl('xone_rust', ('Read',), ['--resource-pattern-type', 'prefixed', '--group', 'xone-parser-standby.'])
        self.acl('xone_router', ('Read',), ['--resource-pattern-type', 'prefixed', '--group', 'quote.'])

    def acl(self, role, operations, resource):
        flags = [item for operation in operations for item in ('--operation', operation)]
        self.kafka_cli('kafka-acls', 'admin', ['--add', '--allow-principal', 'User:CN=' + role, *flags, *resource])

    def kafka_cli(self, tool, role, args, *, host=None, data=None, check=True, timeout=30):
        flag = {'kafka-console-producer': '--producer.config', 'kafka-console-consumer': '--consumer.config'}.get(
            tool, '--command-config')
        return run(['docker', 'exec', '-i', self.kafka, '/opt/kafka/bin/' + tool + '.sh', '--bootstrap-server',
                    host or self.broker, flag, f'/fixture/{role}.properties', *args],
                   data=data, check=check, timeout=timeout)

    def pg_query(self, role, *, identity=None, host='localhost', sslmode='verify-full'):
        cert = f' sslcert=/fixture/{identity}.pem sslkey=/fixture/{identity}.key' if identity else ''
        dsn = (f'host={host} hostaddr=127.0.0.1 port=5432 user={PG_ROLES[role]} dbname=postgres '
               f'sslmode={sslmode} sslrootcert=/fixture/ca.pem connect_timeout=3{cert}')
        return run(['docker', 'exec', self.pg, 'psql', '-At', dsn, '-c',
                    'SELECT current_user, ssl FROM pg_stat_ssl WHERE pid=pg_backend_pid()'], check=False)

    def control_fields(self, role):
        require(role in PG_ROLES, 'invalid PostgreSQL client role')
        return dict(backend='postgres', dsn_file=str(self.directory / f'{role}.dsn'), allow_plaintext_development=False)

    def kafka_fields(self, role):
        require(role in (*CHAINS, 'router'), 'invalid Kafka client role')
        scope = TOPICS if role == 'router' else {role: TOPICS[role]}
        return dict(brokers=[self.broker], topics={CHAINS[owner]: name for owner, name in scope.items()},
                    security_protocol='SSL', allow_plaintext_development=False,
                    tls_ca_file=str(self.directory / 'ca.pem'), tls_cert_file=str(self.directory / f'{role}.pem'),
                    tls_key_file=str(self.directory / f'{role}.key'))

    def http_tls_fields(self, role):
        require(self.owner_http_tls and role in (*CHAINS, 'router'), 'invalid owner HTTP TLS role')
        return dict(ca_file=str(self.directory / 'ca.pem'), cert_file=str(self.http_directory / f'{role}-http.pem'),
                    key_file=str(self.http_directory / f'{role}-http.key'))

    def peer_tls_fields(self, role):
        require(self.router_peer_tls and role in ('client', 'server'), 'invalid Router peer TLS role')
        return dict(ca_file=str(self.peer_directory / 'ca.pem'), cert_file=str(self.peer_directory / f'{role}.pem'),
                    key_file=str(self.peer_directory / f'{role}.key'))

    def kafka_tls_handshake(self, server_name, identity):
        context = ssl.create_default_context(cafile=self.directory / 'ca.pem')
        if identity:
            context.load_cert_chain(self.directory / (identity + '.pem'), self.directory / (identity + '.key'))
        with socket.create_connection(('127.0.0.1', self.kafka_port), timeout=5) as conn:
            with context.wrap_socket(conn, server_hostname=server_name) as secured:
                # Request ApiVersions v0 to force the server to accept client TLS authentication.
                secured.sendall(struct.pack('!Ihhih', 10, 18, 0, 1, -1))
                with secured.makefile('rb') as body:
                    response = body.read(10)
                return len(response) == 10 and struct.unpack('!Iih', response)[1:] == (1, 0)

    def probe(self):
        checks = {}

        def check(name, condition):
            require(condition, 'failed TLS/ACL fixture probe ' + name)
            checks[name] = True

        for role, name in PG_ROLES.items():
            query = self.pg_query(role, identity=role)
            check('postgres_' + role + '_mutual_tls', query.returncode == 0 and query.stdout.strip() == name + '|t')
        for name, failed, expected in (
            ('no_client_cert', self.pg_query('go'), 'requires a valid client certificate'),
            ('wrong_client_identity', self.pg_query('go', identity='rust'), 'certificate authentication failed'),
            ('wrong_server_hostname', self.pg_query('go', identity='go', host='wrong.localhost'), 'does not match host name'),
            ('plaintext', self.pg_query('go', identity='go', sslmode='disable'), 'no encryption'),
        ):
            check('postgres_rejects_' + name, failed.returncode != 0 and expected in failed.stdout)

        check('kafka_published_loopback_mutual_tls', self.kafka_tls_handshake('localhost', 'router'))
        try:
            self.kafka_tls_handshake('not-localhost.invalid', 'router')
        except ssl.SSLCertVerificationError as error:
            check('kafka_rejects_wrong_server_hostname', error.verify_code == 62)
        else:
            check('kafka_rejects_wrong_server_hostname', False)
        try:
            self.kafka_tls_handshake('localhost', None)
        except ssl.SSLError as error:
            check('kafka_rejects_no_client_cert', error.reason in ('TLSV13_ALERT_CERTIFICATE_REQUIRED',
                                                                  'SSLV3_ALERT_BAD_CERTIFICATE',
                                                                  'SSLV3_ALERT_HANDSHAKE_FAILURE'))
        else:
            check('kafka_rejects_no_client_cert', False)

        def produce(role, topic, payload):
            return self.kafka_cli('kafka-console-producer', role,
                                  ['--topic', topic, '--sync', '--producer-property', 'enable.idempotence=false',
                                   '--producer-property', 'delivery.timeout.ms=8000',
                                   '--producer-property', 'request.timeout.ms=4000',
                                   '--producer-property', 'max.block.ms=7000'], data=payload + '\n', check=False)

        def receive(role, topic):
            return self.kafka_cli('kafka-console-consumer', role,
                                  ['--topic', topic, '--partition', '0', '--offset', 'earliest', '--max-messages', '1',
                                   '--timeout-ms', '4500', '--consumer-property', 'isolation.level=read_committed'], check=False)

        for role, topic in TOPICS.items():
            marker = 'fixture-authorized-' + role
            write = produce(role, topic, marker)
            read = receive('router', topic)
            check('kafka_' + role + '_write_and_router_read',
                  write.returncode == read.returncode == 0 and marker in read.stdout.splitlines())
        for name, failed in {
            'router_write': produce('router', TOPICS['go'], 'denied'),
            'go_write_to_rust_topic': produce('go', TOPICS['rust'], 'denied'),
            'ungranted_client_read': receive('ungranted', TOPICS['go']),
        }.items():
            refused = 'TopicAuthorizationException' in failed.stdout or 'TOPIC_AUTHORIZATION_FAILED' in failed.stdout
            require(refused, f'expected a Kafka topic ACL denial for {name}: {failed.stdout[-600:]}')
            checks['kafka_rejects_' + name] = True
        return checks


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.parse_args()
    with TLSAuthorityFixture() as fixture:
        report = dict(scope='LOCAL_CONTROLLED_TLS_FIXTURE', checks=fixture.probe())
    print(json.dumps(report, sort_keys=True))


if __name__ == '__main__':
    main()
