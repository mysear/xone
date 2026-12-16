"""Native-bank boundaries: no saved claims may substitute for replay."""
import base64
import copy
from pathlib import Path
import struct
import json
import tarfile
import tempfile
from unittest.mock import patch
import sys
import unittest
sys.path.insert(0,str(Path(__file__).resolve().parents[1]))
import r01_public_catalog_solana_bank as bank
from r01_public_catalog_solana_rebuild import VerificationError,b58encode

RECAPTURE = bank.BASE.relative_to(bank.ROOT) / 'solana-rebuild/recapture-2026-11-28'


class MainnetWitnessIndependenceTests(unittest.TestCase):
    chain = 'solana:mainnet-beta'
    source = dict(endpoint='https://validator.test:10000',
                  failover_sources=[dict(endpoint='https://stream.blastapi.io:10000')])

    def test_different_ports_and_known_operator_aliases_do_not_create_independence(self):
        owner_rpc_urls = ['https://ledger.test:8899', 'https://[2001:db8:0::2]:8899']
        for url in ('https://VALIDATOR.test.:8899/rpc', 'https://stream.blastapi.io:8899',
                    'https://solana.alchemy.com/v2/key', 'https://ledger.test', 'https://[2001:db8::2]'):
            with self.subTest(url=url):
                with self.assertRaisesRegex(VerificationError, 'mainnet-witness-not-independent'):
                    bank.require_parser_witness_independence(self.chain, self.source, url, owner_rpc_urls)
        bank.require_parser_witness_independence(self.chain, self.source, 'https://independent.test/rpc', owner_rpc_urls)

    def test_mainnet_requires_an_unambiguous_non_loopback_https_witness(self):
        for url in ('http://independent.test', 'https://localhost.:8899', 'https://[::ffff:127.0.0.1]',
                    'https://[::]', 'https://127.1', 'https://%76alidator.test', 'https://independent.test:0',
                    'https://@independent.test', 'https://independent.test#'):
            with self.subTest(url=url), self.assertRaisesRegex(VerificationError, 'mainnet-witness-address'):
                bank.require_parser_witness_independence(self.chain, self.source, url)
        bank.require_parser_witness_independence('solana:localnet', dict(endpoint='http://127.0.0.1:10000'),
                                                 'http://127.0.0.1:8899')

    def test_capture_rejects_a_failover_operator_before_writing_the_owner_config(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / 'catalog.json').write_text(json.dumps(dict(version=1, chain_key=self.chain,
                                                             genesis_hash=bank.GENESIS, pools=[{'id': 'pool'}])))
            source = root / 'source.json'
            source.write_text(json.dumps(dict(self.source, catalog_file='catalog.json', manifest_directory='.',
                                              source_id='primary')))
            output = root / 'capture'
            output.mkdir()
            with self.assertRaisesRegex(VerificationError, 'mainnet-witness-not-independent'):
                bank.capture_owner_config(source, output, publication_witness='https://solana.alchemy.com/v2/key')
            self.assertEqual(list(output.iterdir()), [])
            backup = dict(self.source['failover_sources'][0], source_id='backup',
                          manifest_directory='backup-manifests', token_file='backup-token')
            source.write_text(json.dumps(dict(self.source, catalog_file='catalog.json', manifest_directory='.',
                                              source_id='primary', failover_sources=[backup])))
            config, _, _, _ = bank.capture_owner_config(source, output, publication_witness='https://independent.test')
            saved = json.loads(config.read_text())['yellowstone'][self.chain]['failover_sources'][0]
            for field in ('manifest_directory', 'token_file'):
                self.assertEqual(saved[field], str((root / backup[field]).resolve()))

    def test_offline_and_fresh_replay_recheck_witness_independence_before_auditing_banks(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            auditor = root / 'auditor'
            auditor.touch(mode=0o700)
            config = root / 'config-test.yaml'
            owner_rpc = 'https://ledger.test:8899'
            owner_witness = 'https://ledger.test/rpc'
            capture = dict(mode='parser-only', chain=self.chain, witness_transaction_metadata=True,
                           source_fingerprint=bank.digest(self.source['endpoint'].encode()))

            def configure(publication):
                config.write_text(json.dumps(dict(chains=[dict(key=self.chain, rpc_urls=[owner_rpc])], yellowstone={
                    self.chain: dict(self.source, finalized_witness_rpc_urls=[publication],
                                     require_native_receipt_details_witness=True),
                })))
                capture['publication_witness_sha256'] = bank.digest(publication.encode())

            with patch.object(bank, 'audit_native_archive_pair') as audit:
                configure(owner_witness)
                with self.assertRaisesRegex(VerificationError, 'mainnet-witness-not-independent'):
                    bank.verify_parser_capture(root, auditor, None, config, capture, offline_witness=True)
                configure('https://independent.test/rpc')
                with self.assertRaisesRegex(VerificationError, 'mainnet-witness-not-independent'):
                    bank.verify_parser_capture(root, auditor, owner_witness, config, capture)
                audit.assert_not_called()


class OwnerTransportTests(unittest.TestCase):
    chain = 'solana:mainnet-beta'
    topic = 'canonical.solana.field.v1'

    def plan(self):
        def tls(role):
            return dict(ca_file='ca.pem', cert_file=f'{role}.pem', key_file=f'{role}.key')

        return dict(version=1, scope=bank.OWNER_TRANSPORT_SCOPE, chain_key=self.chain, owner_assignment_version=7,
                    approved_topic=self.topic, api_tls=tls('server'), client_tls=tls('client'),
                    journal=dict(transport='kafka', kafka=dict(brokers=['broker.test:9093'], topics={self.chain: self.topic},
                                 replica_id='observer', chunk_bytes=1024, transaction_timeout_ms=1000, max_tail_records=20,
                                 security_protocol='SSL', allow_plaintext_development=False,
                                 tls_ca_file='ca.pem', tls_cert_file='broker.pem', tls_key_file='broker.key')),
                    control=dict(backend='postgres', dsn_file='db.dsn', instance_id='observer', lease_ttl_ms=12000,
                                 renewal_ms=2000, min_commit_remaining_ms=1000, allow_plaintext_development=False))

    def test_real_owner_config_relative_paths_and_secret_free_offline_projection(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            output = root / 'capture'
            output.mkdir()
            plan = self.plan()
            raw = json.dumps(plan).encode()
            (output / 'owner-transport.json').write_bytes(raw)
            transport = bank.resolved_owner_transport(bank.read_owner_transport(raw, self.chain), root)
            (root / 'catalog.json').write_text(json.dumps(dict(version=1, chain_key=self.chain,
                genesis_hash=bank.GENESIS, pools=[{'id': 'pool'}])))
            source = root / 'source.json'
            source.write_text(json.dumps(dict(endpoint='https://source.test', source_id='primary',
                                              catalog_file='catalog.json', manifest_directory='.')))
            config, _, _, _ = bank.capture_owner_config(source, output, port=9001, owner_transport=transport,
                                                        publication_witness='https://independent.test')
            actual = json.loads(config.read_bytes())
            self.assertEqual(actual['control']['dsn_file'], str(root / 'db.dsn'))
            self.assertEqual(actual['api']['tls']['key_file'], str(root / 'server.key'))
            self.assertEqual(actual['chains'][0]['assignment_version'], 7)
            self.assertEqual(actual['journal']['kafka']['tls_key_file'], str(root / 'broker.key'))
            self.assertEqual(transport['client_tls']['key_file'], str(root / 'client.key'))
            self.assertFalse((root / 'db.dsn').exists())

            metadata = dict(version=1, approval_parent=str(root), approval_sha256=bank.digest(raw),
                            topic_sha256=bank.digest(self.topic.encode()))
            capture = dict(chain=self.chain, owner_transport=metadata)
            approved = bank.pinned_owner_transport(output, capture, actual, bank.parser_capture_build_inputs(config))
            self.assertEqual(approved, metadata)
            with bank.offline_native_config(config, actual, self.chain, approved) as projected:
                saved = json.loads(projected.read_bytes())
                self.assertEqual(saved['control']['backend'], 'disabled')
                self.assertEqual(saved['journal']['transport'], 'http-development')
                self.assertNotIn('tls', saved['api'])
                self.assertEqual(saved['chains'], actual['chains'])
                self.assertEqual(saved['yellowstone'][self.chain]['catalog_file'], str(output / 'catalog.json'))
            self.assertFalse(projected.exists())

            wrong = copy.deepcopy(actual)
            wrong['journal']['kafka']['topics'][self.chain] = 'elsewhere'
            with self.assertRaisesRegex(VerificationError, 'native-capture-owner-transport-config-binding'):
                bank.pinned_owner_transport(output, capture, wrong, {})
            (output / 'owner-transport.json').write_bytes(raw + b'\n')
            with self.assertRaisesRegex(VerificationError, 'native-capture-owner-transport-pin'):
                bank.pinned_owner_transport(output, capture, actual, {})

    def test_development_profile_and_missing_private_route_cannot_qualify(self):
        for case in ('journal', 'control', 'topic'):
            plan = self.plan()
            if case == 'journal':
                plan['journal']['kafka']['security_protocol'] = 'PLAINTEXT'
            elif case == 'control':
                plan['control']['allow_plaintext_development'] = True
            else:
                plan['approved_topic'] = 'local-owner/solana:mainnet-beta'
            with self.subTest(case=case), self.assertRaises(VerificationError):
                bank.read_owner_transport(json.dumps(plan).encode())

        secure = object()
        owner = dict(chains=[dict(key=self.chain)], api=dict(listen='127.0.0.1:9001', auth_token='test-token'))

        def capture(_parser, _config, _archives, _log, _timeout, observe, _observations, **options):
            self.assertIs(options['tls_context'], secure)
            observe(bank.time.monotonic() + 1)

        with (patch.object(bank, 'read_bounded_json', return_value=owner),
              patch.object(bank, 'capture_sealed_archive', side_effect=capture),
              patch.object(bank, 'read_committed_native_bank_pair', return_value=bank.NATIVE_BANK_PAIR_ROUTE_UNAVAILABLE) as pair,
              patch('r01_public_catalog_solana_process.read_http') as legacy):
            with self.assertRaisesRegex(VerificationError, 'native-capture-owner-kafka-publication-route'):
                bank.capture_parser_banks(None, None, None, None, 5, tls_context=secure)
            self.assertEqual(pair.call_args.args[:3], ('https://127.0.0.1:9001', 'test-token', self.chain))
            self.assertIs(pair.call_args.kwargs['tls_context'], secure)
            legacy.assert_not_called()


class ParserCaptureBuildTests(unittest.TestCase):
    @staticmethod
    def executable(path):
        path.write_bytes(path.name.encode())
        path.chmod(0o700)
        return path

    def test_capture_publishes_candidate_binding_only_after_both_binary_checks(self):
        for change_auditor in (False, True):
            with self.subTest(change_auditor=change_auditor), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary).resolve()
                parser = self.executable(root / 'parser')
                auditor = self.executable(root / 'auditor')
                output = root / 'capture'
                manifest_path = root / 'manifest.json'
                manifest_sha = 'a' * 64
                candidate = {
                    'source': {'commit': 'b' * 40},
                    'artifacts': {
                        role: {'sha256': bank.digest(path.read_bytes()), 'size_bytes': path.stat().st_size}
                        for role, path in (('rust-parser', parser), ('rust-source-evidence', auditor))
                    },
                }

                def configure(source_file, directory, port, *, publication_witness):
                    config = directory / 'config-test.yaml'
                    config.write_bytes(b'{"private_config":"test"}')
                    (directory / 'catalog.json').write_bytes(b'{"pools":[]}')
                    return config, directory / 'archives', {'source_id': 's', 'endpoint': 'https://source.test'}, {
                        'chain_key': 'solana:localnet',
                    }

                def verify(directory, selected_auditor, witness, config, capture, **options):
                    self.assertEqual(selected_auditor, auditor)
                    self.assertEqual(capture['owner_build'], dict(
                        manifest_sha256=manifest_sha, source_commit='b' * 40,
                        rust_parser_sha256=bank.digest(parser.read_bytes()),
                        rust_source_evidence_sha256=bank.digest(auditor.read_bytes()),
                        owner_config_sha256=bank.digest(config.read_bytes()),
                        catalog_sha256=bank.digest((directory / 'catalog.json').read_bytes()),
                    ))
                    if change_auditor:
                        auditor.write_bytes(b'other executable bytes')
                    return {'verification': {'passed': True}, 'capture': capture,
                            'consecutive_predecessor': {'rpc_witness': {
                                'genesis': {'raw_response_sha256': 'c' * 64},
                                'block': {'raw_response_sha256': 'd' * 64},
                            }}, 'rpc_witness': {'genesis': {'raw_response_sha256': 'e' * 64},
                                                'block': {'raw_response_sha256': 'f' * 64}}}

                def capture():
                    return bank.capture_parser_only_archive(
                        parser, auditor, root / 'source.json', 'https://witness.test', output, 5,
                        candidate_build_manifest=manifest_path, candidate_build_manifest_sha256=manifest_sha,
                    )

                with (patch('r01_public_catalog_solana_process.free_port', return_value=9000),
                      patch.object(bank, 'read_build_manifest', return_value=candidate) as read_manifest,
                      patch.object(bank, 'capture_owner_config', side_effect=configure),
                      patch.object(bank, 'capture_parser_banks', return_value=((None, None), [], [])) as live,
                      patch.object(bank, 'record_captured_bank', side_effect=lambda *args: {}),
                      patch.object(bank, 'verify_parser_capture', side_effect=verify)):
                    if change_auditor:
                        with self.assertRaisesRegex(ValueError, 'build artifact mismatch for rust-source-evidence'):
                            capture()
                    else:
                        self.assertEqual(capture(), {'passed': True})
                read_manifest.assert_called_once_with(manifest_path, manifest_sha)
                self.assertEqual(live.call_args.args[0], parser)
                recorded = json.loads((output / 'capture.json').read_bytes())
                self.assertEqual('owner_build' in recorded, not change_auditor)
                self.assertEqual('rpc_witness_response_sha256' in recorded, not change_auditor)
                self.assertEqual(recorded['version'], 3)
                evidence_file = output / 'evidence.json'
                self.assertEqual(evidence_file.exists(), not change_auditor)
                if not change_auditor:
                    self.assertEqual(json.loads(evidence_file.read_bytes())['capture'], recorded)
                    self.assertEqual(recorded['rpc_witness_response_sha256'], {
                        'predecessor': {'genesis': 'c' * 64, 'block': 'd' * 64},
                        'terminal': {'genesis': 'e' * 64, 'block': 'f' * 64},
                    })

    def test_replay_rejects_reencoded_witness_responses_even_with_valid_body_digests(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            source, witness = 'https://source.test', 'https://witness.test'
            chain = 'solana:localnet'
            config = root / 'config-test.yaml'
            config.write_text(json.dumps({'yellowstone': {chain: {
                'endpoint': source, 'finalized_witness_rpc_urls': [witness],
                'require_native_receipt_details_witness': True,
            }}}))
            capture = dict(mode='parser-only', chain=chain, witness_transaction_metadata=True,
                           source_fingerprint=bank.digest(source.encode()), published_banks=[],
                           publication_witness_sha256=bank.digest(witness.encode()))

            def rpc_witness(raw):
                return dict(raw_response_sha256=bank.digest(raw), raw_response_base64=base64.b64encode(raw).decode(),
                            endpoint_fingerprint=capture['publication_witness_sha256'], response=json.loads(raw))

            responses = {'genesis': rpc_witness(b'{"result":"genesis"}'), 'block': rpc_witness(b'{"result":{}}')}
            evidence = dict(capture=capture, consecutive_predecessor={'rpc_witness': copy.deepcopy(responses)},
                            rpc_witness=copy.deepcopy(responses))
            capture['rpc_witness_response_sha256'] = bank.parser_capture_witness_digests(evidence)
            auditor = self.executable(root / 'auditor')
            path = root / 'evidence.json'

            def replay():
                path.write_text(json.dumps(evidence))
                return bank.verify_parser_capture(root, auditor, None, config, capture, offline_witness=True)

            with self.assertRaisesRegex(VerificationError, 'native-capture-bank-continuity'):
                replay()
            for selected in (evidence['consecutive_predecessor'], evidence):
                with self.subTest(terminal=selected is evidence):
                    records = selected['rpc_witness']
                    replacement = rpc_witness(b'{ "result": {} }')
                    self.assertEqual(replacement['response'], records['block']['response'])
                    records['block'] = replacement
                    with self.assertRaisesRegex(VerificationError, 'native-capture-retained-witness-response-digest'):
                        replay()
                    records['block'] = responses['block']

    def test_replay_rejects_changed_build_inputs_or_retained_capture(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            config = root / 'config-test.yaml'
            catalog = root / 'catalog.json'
            chain = 'solana:localnet'
            source, witness = 'https://source.test', 'https://witness.test'
            config.write_text(json.dumps({'yellowstone': {chain: {
                'endpoint': source, 'catalog_file': 'catalog.json', 'finalized_witness_rpc_urls': [witness],
                'require_native_receipt_details_witness': True,
            }}}))
            catalog.write_text('{}')
            auditor = self.executable(root / 'auditor')
            capture = dict(mode='parser-only', chain=chain, witness_transaction_metadata=True,
                           source_fingerprint=bank.digest(source.encode()),
                           publication_witness_sha256=bank.digest(witness.encode()))
            self.assertIsNone(bank.parser_capture_build(capture))
            old_capture = capture.copy()
            capture['owner_build'] = dict(manifest_sha256='a' * 64, source_commit='b' * 40,
                                          rust_parser_sha256='c' * 64, rust_source_evidence_sha256='d' * 64,
                                          **bank.parser_capture_build_inputs(config))

            def replay():
                return bank.verify_parser_capture(root, auditor, None, config, capture, offline_witness=True)

            for path in (config, catalog):
                with self.subTest(path=path.name):
                    original = path.read_bytes()
                    path.write_bytes(original + b' ')
                    with self.assertRaisesRegex(VerificationError, 'native-capture-build-input-changed'):
                        replay()
                    path.write_bytes(original)
            (root / 'evidence.json').write_text(json.dumps({'capture': old_capture, 'consecutive_predecessor': {}}))
            with self.assertRaisesRegex(VerificationError, 'native-capture-retained-witness-binding'):
                replay()
            capture['owner_build']['manifest_sha256'] = 'A' * 64
            with self.assertRaisesRegex(VerificationError, 'native-capture-owner-build'):
                replay()


class NativeArchiveWitnessTests(unittest.TestCase):
    def test_sealed_bank_boundary_comes_from_the_new_audit_even_for_older_captures(self):
        old = {'checksum': '1' * 64}
        before = dict(scope_sha256='2' * 64, state_sha256='3' * 64)
        after = dict(scope_sha256='2' * 64, state_sha256='4' * 64)
        boundary = dict(parent_state=before, bank_state=after)
        audited = dict(old, bank_account_boundary=boundary)
        published = dict(bank_account_state=after)
        self.assertEqual(bank.verify_archive_account_boundary(audited, old, published), boundary)
        self.assertEqual(bank.verify_archive_account_boundary(audited, audited, published), boundary)
        self.assertIsNone(bank.verify_archive_account_boundary(old, old, published))
        with self.assertRaisesRegex(VerificationError, 'bank-account-boundary'):
            bank.verify_archive_account_boundary(audited, audited, dict(bank_account_state=before))
        modified = dict(audited, bank_account_boundary=dict(boundary, parent_state=after))
        with self.assertRaisesRegex(VerificationError, 'owner-offline-report-conflict'):
            bank.verify_archive_account_boundary(audited, modified, published)

    @staticmethod
    def owner_report(chain, checksum, slot, blockhash, commit_id):
        catalog = '2' * 64
        selected = {'bank': {'slot': slot},
                    'block': {'chain_key': chain, 'number_or_slot': slot, 'hash': blockhash},
                    'scope_hash': '3' * 64, 'adapter_set_hash': '4' * 64,
                    'pools': [{'pool_id': 'fixture'}], 'accounts': {'fixture': {}}}
        evidence = {'archive_checksum': checksum, 'catalog_identity': catalog, 'selected': selected}
        return {'scope': 'offline-native-wal-segment', 'evidence_only': True, 'checksum': checksum,
                'chain': chain, 'commit_id': commit_id, 'catalog_identity': catalog, 'bank_evidence': evidence,
                'bank_evidence_sha256': bank.canonical_json_digest(evidence)}

    def consecutive_reports(self):
        chain = 'solana:localnet'
        first = self.owner_report(chain, 'a' * 64, 42, 'first', 'segment-first')
        second = self.owner_report(chain, 'b' * 64, 44, 'second', 'segment-second')
        observations = []
        for index, (report, parent_slot, parent_hash) in enumerate(((first, 40, 'parent'), (second, 42, 'first'))):
            evidence = report['bank_evidence']
            selected = evidence['selected']
            selected['block'].update(parent_hash=parent_hash, timestamp_ms=1000 + 1000 * index)
            selected['parent_bank'] = {'slot': parent_slot}
            report['bank_evidence_sha256'] = bank.canonical_json_digest(evidence)
            reference = {'block': selected['block'], 'scope_hash': selected['scope_hash'],
                         'adapter_set_hash': selected['adapter_set_hash'], 'journal_seq': 3 + index,
                         'canonical_epoch': 1, 'schema_version': 1, 'online_generation': 1,
                         'writer_epoch': 1, 'owner_service': 'chain-parser-rust', 'owner_assignment_version': 1}
            observations.append({'snapshot_ref': reference})
        return (first, second), observations

    def parser_source_capture(self, directory, successor_source):
        reports, observations = self.consecutive_reports()
        chain = reports[0]['chain']
        witness = 'https://independent.test/rpc'
        witness_sha256 = bank.digest(witness.encode())
        stream = dict(source_id='primary', endpoint='https://primary.test:10000',
                      failover_sources=[dict(source_id='backup', endpoint='https://backup.test:10000')],
                      finalized_witness_rpc_urls=[witness], require_native_receipt_details_witness=True)
        config = directory / 'config.json'
        config.write_text(json.dumps({'yellowstone': {chain: stream}}))
        sources = bank.parser_capture_sources(stream)
        pool = '11111111111111111111111111111111'
        pins = []
        sources_in_order = ('primary', successor_source)
        for index, (report, observation, source_id) in enumerate(zip(reports, observations, sources_in_order, strict=True)):
            evidence = report['bank_evidence']
            selected = evidence['selected']
            selected['bank']['bank_id'] = 7 + index
            selected.update(source_id=source_id, session_id=f'session-{index}', wal_generation=index + 1,
                            manifest_sha256='5' * 64, cursor=dict(sequence=8 + index, record_sha256='6' * 64),
                            pools=[{'pool_id': pool}], scope_hash=bank.canonical_json_digest([pool]),
                            native_transactions=dict(ordered_receipts_sha256='7' * 64,
                                                     ordered_receipt_details_sha256='8' * 64))
            report['bank_evidence_sha256'] = bank.canonical_json_digest(evidence)
            block = selected['block']
            witnessed = dict(source_sha256=witness_sha256, slot=block['number_or_slot'], blockhash=block['hash'],
                             parent_slot=selected['parent_bank']['slot'], previous_blockhash=block['parent_hash'])
            observation['snapshot_ref']['scope_hash'] = selected['scope_hash']
            observation['owner_source'] = dict(
                source_id=source_id, session_id=selected['session_id'], wal_generation=selected['wal_generation'],
                manifest_sha256=selected['manifest_sha256'], bank_id=selected['bank']['bank_id'],
                wal_cursor=selected['cursor']['sequence'], wal_record_sha256=selected['cursor']['record_sha256'],
                catalog_identity=evidence['catalog_identity'], finalized_witness=witnessed,
            )
            # The predecessor's segment may end on a later Bank from the backup.
            terminal = dict(source_id='backup' if index == 0 else source_id, bank=selected['bank'], blockhash=block['hash'])
            report['finalized_witness'] = witnessed
            if index == 0:
                terminal.update(bank={'slot': 44, 'bank_id': 8}, blockhash='second')
                report['finalized_witness'] = dict(witnessed, slot=44, blockhash='second',
                                                   parent_slot=42, previous_blockhash='first')
            report['banks'] = [terminal]
            receipt = dict(checksum=report['checksum'], commit=dict(chain=chain, **terminal))
            captured = bank.CapturedBank(directory / report['commit_id'], receipt, block['number_or_slot'], block['hash'], report)
            name = 'owner-bank.json' if index else 'owner-bank-predecessor.json'
            pins.append(bank.record_captured_bank(directory, captured, chain, None, name, sources))
        capture = dict(pins[1], predecessor=pins[0], mode='parser-only', witness_transaction_metadata=True,
                       source_fingerprint=bank.digest(stream['endpoint'].encode()),
                       publication_witness_sha256=witness_sha256, published_banks=observations)
        return config, witness, reports, capture

    def test_configured_failover_bank_replays_with_its_pinned_endpoint(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            auditor = Path(sys.executable)
            config, witness, reports, capture = self.parser_source_capture(root, 'backup')
            self.assertEqual(capture['predecessor']['selected_source']['source_id'], 'primary')
            self.assertEqual(reports[0]['banks'][-1]['source_id'], 'backup')
            self.assertEqual(capture['selected_source'], {
                'source_id': 'backup', 'endpoint_sha256': bank.digest(b'https://backup.test:10000'),
            })
            with (patch.object(bank, 'audit_native_archive_pair', return_value=reports),
                  patch.object(bank, 'verify_native_report', side_effect=lambda *args, **kw: {'verification': {}})):
                result = bank.verify_parser_capture(root, auditor, witness, config, capture)
                self.assertEqual(result['verification']['selected_source'], capture['selected_source'])
                self.assertEqual(result['consecutive_predecessor']['verification']['selected_source'],
                                 capture['predecessor']['selected_source'])

                corrupt = copy.deepcopy(capture)
                corrupt['published_banks'][1]['owner_source']['source_id'] = 'unconfigured'
                with self.assertRaisesRegex(VerificationError, 'native-capture-owner-identity'):
                    bank.verify_parser_capture(root, auditor, witness, config, corrupt)
                corrupt = copy.deepcopy(capture)
                corrupt['selected_source']['endpoint_sha256'] = '0' * 64
                with self.assertRaisesRegex(VerificationError, 'native-capture-owner-source-pin'):
                    bank.verify_parser_capture(root, auditor, witness, config, corrupt)
                corrupt = copy.deepcopy(capture)
                corrupt['published_banks'][1]['owner_source']['source_id'] = 'primary'
                corrupt['selected_source'] = copy.deepcopy(corrupt['predecessor']['selected_source'])
                with self.assertRaisesRegex(VerificationError, 'native-capture-owner-publication-binding'):
                    bank.verify_parser_capture(root, auditor, witness, config, corrupt)
                corrupt = copy.deepcopy(capture)
                del corrupt['selected_source'], corrupt['predecessor']['selected_source']
                with self.assertRaisesRegex(VerificationError, 'native-capture-owner-source-pin'):
                    bank.verify_parser_capture(root, auditor, witness, config, corrupt)

    def test_legacy_parser_only_archive_without_source_pins_still_replays_primary(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            auditor = Path(sys.executable)
            config, witness, reports, capture = self.parser_source_capture(root, 'primary')
            del capture['selected_source'], capture['predecessor']['selected_source']
            with (patch.object(bank, 'audit_native_archive_pair', return_value=reports),
                  patch.object(bank, 'verify_native_report', side_effect=lambda *args, **kw: {'verification': {}})):
                result = bank.verify_parser_capture(root, auditor, witness, config, capture)
            self.assertEqual(result['verification']['selected_source']['source_id'], 'primary')
            self.assertTrue(result['verification']['parent_account_state_verified'])

    def committed_handoff(self, scopes, first_sequence):
        _, observations = self.consecutive_reports()
        if scopes['before'] != scopes['after']:
            observations[0]['snapshot_ref']['block'].update(hash=b58encode(b'a' * 32), parent_hash=b58encode(b'p' * 32))
            observations[1]['snapshot_ref']['block'].update(hash=b58encode(b'b' * 32), parent_hash=b58encode(b'a' * 32))
        records = []
        for index, (label, observation) in enumerate(zip(('before', 'after'), observations, strict=True)):
            reference = observation['snapshot_ref']
            reference.update(scope_hash=bank.canonical_json_digest(scopes[label]),
                             online_generation=1 + index, journal_seq=first_sequence + index)
            block = reference['block']
            observation['owner_source'] = dict(
                source_id='primary', session_id=f'session-{index}', bank_id=100 + index,
                wal_generation=1, wal_cursor=10 + index, wal_record_sha256='f' * 64,
                manifest_sha256=('b' if index else 'a') * 64, manifest_bytes=1024, proto_commit=bank.PROJECTION_SCHEMA_COMMIT,
                catalog_identity='a' * 64, catalog_revision=1,
                bank_account_state=dict(scope_sha256='d' * 64, state_sha256='e' * 64),
                finalized_witness=dict(source_sha256='c' * 64, slot=block['number_or_slot'],
                                       blockhash=block['hash'], parent_slot=42 if index else 40,
                                       previous_blockhash=block['parent_hash']))
            pools = [{'pool_id': pool_id} for pool_id in scopes[label]]
            record_id = f"{reference['block']['chain_key']}/{reference['online_generation']}/{reference['journal_seq']}"
            records.append(dict(reference=copy.deepcopy(reference), kind='ONLINE_BASELINE_COMMIT', record_id=record_id,
                                pools=pools, payload_hash=bank.canonical_json_digest(pools)))
        old, new = (row['owner_source'] for row in observations)
        origin = {key: old[key] for key in ('source_id', 'session_id', 'bank_id', 'wal_generation', 'wal_cursor',
                                             'wal_record_sha256', 'catalog_identity', 'catalog_revision')}
        new['scope_transition'] = dict(
            version=1, previous=copy.deepcopy(observations[0]['snapshot_ref']), previous_native=origin,
            previous_accounts=old['bank_account_state'].copy(), previous_manifest_sha256=old['manifest_sha256'],
            source_id=new['source_id'], session_id=new['session_id'], first_bank=dict(slot=44, bank_id=new['bank_id']),
            first_bank_blockhash=new['finalized_witness']['blockhash'], first_manifest_sha256=new['manifest_sha256'],
            parent_accounts=old['bank_account_state'].copy(), shared_accounts=old['bank_account_state'].copy(),
            shared_count=1)
        return {'observations': observations, 'journal': records}

    def capture_committed_handoff(self, directory, scopes, replies):
        config = directory / 'config.json'
        config.write_text(json.dumps({'chains': [{'key': 'solana:localnet'}],
                                      'api': {'auth_token': 'test', 'listen': '127.0.0.1:9001'}}))
        sealed = object()

        def capture_archive(_parser, _config, _archives, _log, timeout, observe, published, *,
                            scope_handoff, allow_generation_advance):
            self.assertTrue(scope_handoff)
            self.assertTrue(allow_generation_advance)
            deadline = bank.time.monotonic() + timeout
            for _ in replies:
                self.assertEqual(published, [])
                observe(deadline)
            self.assertEqual(len(published), 2)
            observe(deadline)
            return sealed

        with (patch.object(bank, 'capture_sealed_archive', side_effect=capture_archive),
              patch.object(bank, 'read_committed_scope_handoff', side_effect=replies) as read,
              patch('r01_public_catalog_solana_process.read_http',
                    side_effect=AssertionError('committed handoff read must not fall back to baseline'))):
            archived, observations, records = bank.capture_parser_banks(
                Path('parser'), config, directory, directory / 'parser.log', 5, expected_handoff=scopes)
        self.assertIs(archived, sealed)
        return observations, records, [call.args[:4] for call in read.call_args_list]

    def test_native_capture_reads_both_committed_banks_without_observing_either_live(self):
        pools = [b58encode(bytes(32))]
        receipt = self.committed_handoff({'before': pools, 'after': pools}, 8)
        first, second = receipt['observations']
        second['owner_source'].pop('scope_transition')
        sealed = object()

        def capture_archive(_parser, _config, _archives, _log, timeout, observe, published, *,
                            scope_handoff, allow_generation_advance):
            self.assertFalse(scope_handoff)
            self.assertTrue(allow_generation_advance)
            deadline = bank.time.monotonic() + timeout
            observe(deadline)
            self.assertEqual(published, [])
            observe(deadline)
            self.assertEqual(len(published), 2)
            return sealed

        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            config = directory / 'config.json'
            config.write_text(json.dumps({'chains': [{'key': 'solana:localnet'}],
                                          'api': {'auth_token': 'test', 'listen': '127.0.0.1:9001'}}))
            with (patch.object(bank, 'capture_sealed_archive', side_effect=capture_archive),
                  patch.object(bank, 'read_committed_native_bank_pair', side_effect=[None, receipt]),
                  patch('r01_public_catalog_solana_process.read_http',
                        side_effect=AssertionError('retained Bank pair must not require live baseline samples'))):
                archived, observations, records = bank.capture_parser_banks(
                    Path('parser'), config, directory, directory / 'parser.log', 5, expected_scope=pools)
        self.assertIs(archived, sealed)
        self.assertEqual(observations, [dict(row, observation_method='committed_native_bank_pair')
                                       for row in receipt['observations']])
        self.assertEqual(records, receipt['journal'])
        self.assertEqual(bank.committed_native_bank_pair_for_scope(receipt, 'solana:localnet', 9, pools), (9, [], []))

    def test_committed_capture_rejects_unbound_finalized_witnesses_before_archive_reads(self):
        pools = [b58encode(bytes(32))]
        scopes = {'before': pools, 'after': sorted([*pools, b58encode(b'a' * 32)])}
        for verify, approved in ((bank.committed_handoff_for_scope, scopes),
                                 (bank.committed_native_bank_pair_for_scope, pools)):
            receipt = self.committed_handoff(scopes if approved is scopes else dict(before=pools, after=pools), 8)
            if approved is pools:
                receipt['observations'][1]['owner_source'].pop('scope_transition')
            for index in (0, 1):
                for field, value in (('slot', 41), ('blockhash', 'wrong'), ('previous_blockhash', 'wrong'),
                                     ('parent_slot', 44), ('source_sha256', 'unbound')):
                    with self.subTest(verify=verify.__name__, index=index, field=field):
                        invalid = copy.deepcopy(receipt)
                        invalid['observations'][index]['owner_source']['finalized_witness'][field] = value
                        with self.assertRaisesRegex(VerificationError, 'native-capture-publication-witness'):
                            verify(invalid, 'solana:localnet', 0, approved)

    def test_committed_pairs_require_complete_lineage_on_both_sides_or_neither(self):
        pools = [b58encode(bytes(32))]
        scopes = {'before': pools, 'after': sorted([*pools, b58encode(b'a' * 32)])}
        fields = ('proto_commit', 'manifest_bytes', 'catalog_revision', 'bank_account_state')
        for verify, approved in ((bank.committed_handoff_for_scope, scopes),
                                 (bank.committed_native_bank_pair_for_scope, pools)):
            receipt = self.committed_handoff(scopes if approved is scopes else dict(before=pools, after=pools), 8)
            if approved is pools:
                receipt['observations'][1]['owner_source'].pop('scope_transition')
            self.assertEqual(verify(receipt, 'solana:localnet', 0, approved)[0], 9)
            for index in (0, 1):
                for field in fields:
                    with self.subTest(verify=verify.__name__, index=index, missing=field):
                        invalid = copy.deepcopy(receipt)
                        invalid['observations'][index]['owner_source'].pop(field)
                        with self.assertRaisesRegex(VerificationError, 'native-capture-publication-lineage'):
                            verify(invalid, 'solana:localnet', 0, approved)
                for field, value in (('proto_commit', 'f' * 40), ('manifest_bytes', True), ('manifest_bytes', 0),
                                     ('catalog_revision', 0), ('catalog_revision', 2), ('catalog_revision', 1 << 64),
                                     ('bank_account_state', dict(scope_sha256='e' * 64, state_sha256='0' * 64)),
                                     ('source_id', 'a b'), ('session_id', 'session_0'),
                                     ('wal_generation', False), ('wal_cursor', 0), ('wal_record_sha256', 'A' * 64),
                                     ('manifest_sha256', '0' * 64), ('catalog_identity', 'invalid')):
                    with self.subTest(verify=verify.__name__, index=index, field=field, value=value):
                        invalid = copy.deepcopy(receipt)
                        invalid['observations'][index]['owner_source'][field] = value
                        with self.assertRaisesRegex(VerificationError, 'native-capture-publication-lineage'):
                            verify(invalid, 'solana:localnet', 0, approved)
            for row in receipt['observations']:
                row['owner_source'].update(dict.fromkeys(fields))
            with self.assertRaisesRegex(VerificationError, 'native-capture-publication-lineage'):
                verify(receipt, 'solana:localnet', 0, approved)
            for row in receipt['observations']:
                for field in fields:
                    row['owner_source'].pop(field)
            self.assertEqual(verify(receipt, 'solana:localnet', 0, approved)[0], 9)

    def test_handoff_catalog_discovery_allows_new_identity_but_no_revision_regression(self):
        pools = [b58encode(bytes(32))]
        scopes = {'before': pools, 'after': sorted([*pools, b58encode(b'a' * 32)])}
        receipt = self.committed_handoff(scopes, 8)
        old, new = (row['owner_source'] for row in receipt['observations'])
        new['catalog_identity'] = 'b' * 64
        self.assertEqual(bank.committed_handoff_for_scope(receipt, 'solana:localnet', 0, scopes)[0], 9)
        old['catalog_revision'] = new['scope_transition']['previous_native']['catalog_revision'] = 2
        with self.assertRaisesRegex(VerificationError, 'native-capture-publication-lineage'):
            bank.committed_handoff_for_scope(receipt, 'solana:localnet', 0, scopes)

    def test_committed_handoff_checks_origin_and_allows_intermediate_banks(self):
        pools = [b58encode(bytes(32))]
        scopes = {'before': pools, 'after': sorted([*pools, b58encode(b'a' * 32)])}
        receipt = self.committed_handoff(scopes, 8)
        regressed = copy.deepcopy(receipt)
        regressed['observations'][1]['snapshot_ref']['block']['timestamp_ms'] = 999
        regressed['journal'][1]['reference']['block']['timestamp_ms'] = 999
        with self.assertRaisesRegex(VerificationError, 'native-capture-scope-handoff'):
            bank.committed_handoff_for_scope(regressed, 'solana:localnet', 0, scopes)
        for path, value in (('previous_native.wal_cursor', 11), ('previous_native.source_id', 'other'),
                            ('previous_native.wal_generation', True), ('previous_native.catalog_revision', 3),
                            ('previous_manifest_sha256', 'd' * 64), ('previous_accounts.state_sha256', 'f' * 64),
                            ('parent_accounts.scope_sha256', 'c' * 64), ('shared_accounts.state_sha256', '0' * 64),
                            ('first_manifest_sha256', 'a' * 64), ('first_bank.bank_id', 102),
                            ('first_bank_blockhash', 'other'), ('session_id', 'other')):
            with self.subTest(path=path):
                invalid = copy.deepcopy(receipt)
                target = invalid['observations'][1]['owner_source']['scope_transition']
                *keys, field = path.split('.')
                for key in keys:
                    target = target[key]
                target[field] = value
                with self.assertRaisesRegex(VerificationError, 'native-capture-scope-handoff-origin'):
                    bank.committed_handoff_for_scope(invalid, 'solana:localnet', 0, scopes)
        for row in receipt['observations']:
            for key in ('proto_commit', 'manifest_bytes', 'catalog_revision', 'bank_account_state'):
                row['owner_source'].pop(key)
        self.assertEqual(bank.committed_handoff_for_scope(receipt, 'solana:localnet', 0, scopes)[0], 9)
        after = receipt['observations'][1]
        intermediate = b58encode(b'i' * 32)
        after['snapshot_ref']['block']['parent_hash'] = intermediate
        receipt['journal'][1]['reference'] = copy.deepcopy(after['snapshot_ref'])
        source = after['owner_source']
        source['finalized_witness'].update(parent_slot=43, previous_blockhash=intermediate)
        source['scope_transition'].update(first_bank=dict(slot=43, bank_id=90), first_bank_blockhash=intermediate,
                                          first_manifest_sha256='d' * 64)
        self.assertEqual(bank.committed_handoff_for_scope(receipt, 'solana:localnet', 0, scopes)[0], 9)
        source['scope_transition']['first_bank_blockhash'] = b58encode(b'w' * 32)
        with self.assertRaisesRegex(VerificationError, 'native-capture-scope-handoff-origin'):
            bank.committed_handoff_for_scope(receipt, 'solana:localnet', 0, scopes)

    def test_handoff_first_bank_precedes_publication_parent(self):
        pools = [b58encode(bytes(32))]
        scopes = {'before': pools, 'after': sorted([*pools, b58encode(b'a' * 32)])}
        receipt = self.committed_handoff(scopes, 8)
        before, after = receipt['observations']
        previous = before['snapshot_ref']['block']
        block = after['snapshot_ref']['block']
        block.update(number_or_slot=45, parent_hash=b58encode(b'm' * 32))
        receipt['journal'][1]['reference'] = copy.deepcopy(after['snapshot_ref'])
        source = after['owner_source']
        source['finalized_witness'].update(slot=45, parent_slot=44, previous_blockhash=block['parent_hash'])
        proof = source['scope_transition']
        proof.update(first_bank=dict(slot=43, bank_id=90), first_bank_blockhash=b58encode(b'i' * 32),
                     first_manifest_sha256='d' * 64)
        self.assertEqual(bank.committed_handoff_for_scope(receipt, 'solana:localnet', 0, scopes)[0], 9)
        for bad_hash in ('', 'bad', '0' * 64, '0' * 44, '1' * 32, b58encode(b'i' * 31),
                         previous['parent_hash'], previous['hash'], block['parent_hash'], block['hash']):
            with self.subTest(first_hash=bad_hash):
                proof['first_bank_blockhash'] = bad_hash
                with self.assertRaisesRegex(VerificationError, 'native-capture-scope-handoff-origin'):
                    bank.committed_handoff_for_scope(receipt, 'solana:localnet', 0, scopes)

    def test_native_pair_archive_revalidates_both_journal_rows_against_the_replayed_banks(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            config, witness, reports, capture = self.parser_source_capture(directory, 'primary')
            records = []
            for report, observation in zip(reports, capture['published_banks'], strict=True):
                observation['observation_method'] = 'committed_native_bank_pair'
                reference = observation['snapshot_ref']
                pools = report['bank_evidence']['selected']['pools']
                record_id = f"{reference['block']['chain_key']}/{reference['online_generation']}/{reference['journal_seq']}"
                records.append(dict(reference=reference, kind='ONLINE_BASELINE_COMMIT', record_id=record_id,
                                    pools=pools, payload_hash=bank.canonical_json_digest(pools)))
            path = directory / 'bank-pair-journal.json'
            path.write_text(json.dumps(records))
            capture['bank_pair_journal_sha256'] = bank.digest(path.read_bytes())
            with (patch.object(bank, 'audit_native_archive_pair', return_value=reports),
                  patch.object(bank, 'verify_native_report', side_effect=lambda *args, **kw: {'verification': {}})):
                result = bank.verify_parser_capture(directory, Path(sys.executable), witness, config, capture)
                self.assertTrue(result['verification']['journal_publications_verified'])
                partial = copy.deepcopy(capture)
                partial['published_banks'][1]['owner_source']['manifest_bytes'] = 1024
                with self.assertRaisesRegex(VerificationError, 'native-capture-publication-lineage'):
                    bank.verify_parser_capture(directory, Path(sys.executable), witness, config, partial)
                records[1]['pools'] = [{'pool_id': 'other-pool'}]
                records[1]['payload_hash'] = bank.canonical_json_digest(records[1]['pools'])
                path.write_text(json.dumps(records))
                capture['bank_pair_journal_sha256'] = bank.digest(path.read_bytes())
                with self.assertRaisesRegex(VerificationError, 'native-capture-bank-pair-journal-binding'):
                    bank.verify_parser_capture(directory, Path(sys.executable), witness, config, capture)

    def test_committed_scope_handoff_waits_then_advances_past_unrelated_publication(self):
        approved = {'before': [b58encode(bytes(32))], 'after': sorted([b58encode(bytes(32)), b58encode(b'a' * 32)])}
        unrelated = {'before': [b58encode(b'b' * 32)], 'after': sorted([b58encode(b'b' * 32), b58encode(b'c' * 32)])}
        expected = self.committed_handoff(approved, 8)
        replies = [None, self.committed_handoff(unrelated, 3), bank.RETRY_RETAINED_BANK, expected]
        with tempfile.TemporaryDirectory() as temporary:
            observations, records, polls = self.capture_committed_handoff(Path(temporary), approved, replies)
        self.assertEqual(observations, [dict(row, observation_method='committed_scope_handoff')
                                       for row in expected['observations']])
        self.assertEqual(records, expected['journal'])
        self.assertEqual(polls, [('http://127.0.0.1:9001', 'test', 'solana:localnet', after) for after in (0, 0, 4, 4)])

    def test_committed_scope_handoff_rejects_wrong_journal_binding_or_stale_cursor(self):
        approved = {'before': [b58encode(bytes(32))], 'after': sorted([b58encode(bytes(32)), b58encode(b'a' * 32)])}
        unrelated = {'before': [b58encode(b'b' * 32)], 'after': sorted([b58encode(b'b' * 32), b58encode(b'c' * 32)])}
        old = self.committed_handoff(unrelated, 3)
        for field, value in (('payload_hash', '0' * 64), ('record_id', 'solana:localnet/2/10')):
            with self.subTest(field=field), tempfile.TemporaryDirectory() as temporary:
                corrupted = self.committed_handoff(approved, 8)
                corrupted['journal'][1][field] = value
                with self.assertRaisesRegex(VerificationError, 'native-capture-handoff-journal-binding'):
                    self.capture_committed_handoff(Path(temporary), approved, [corrupted])
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(VerificationError, 'native-capture-committed-handoff-cursor'):
                self.capture_committed_handoff(Path(temporary), approved, [old, old])

    def test_live_window_retries_joint_read_for_distinct_segments(self):
        reports, observations = self.consecutive_reports()
        receipts = []
        for report, observation in zip(reports, observations, strict=True):
            block = observation['snapshot_ref']['block']
            receipts.insert(0, (Path(report['commit_id']), {'checksum': report['checksum'],
                               'commit': {'chain': report['chain'], 'bank': {'slot': block['number_or_slot']},
                                          'commit_id': report['commit_id'], 'blockhash': block['hash']}}))
        self.assertTrue(bank.consecutive_live_banks(*(row['snapshot_ref'] for row in observations)))
        self.assertFalse(bank.consecutive_live_banks(
            observations[0]['snapshot_ref'], dict(observations[1]['snapshot_ref'], journal_seq=5)))
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            config = root / 'config.json'
            config.write_text(json.dumps({'api': {'auth_token': 'test', 'listen': '127.0.0.1:9001'}}))
            with (patch.object(bank, 'capture_process') as process,
                  patch.object(bank, 'capture_receipts', return_value=receipts),
                  patch.object(bank, 'read_retained_bank_pair_across_segments',
                               side_effect=[bank.RETRY_RETAINED_BANK, list(reports)]) as read,
                  patch.object(bank, 'read_retained_bank') as read_single,
                  patch.object(bank.time, 'sleep')):
                process.return_value.__enter__.return_value.poll.return_value = None
                pinned = bank.capture_sealed_archive(Path('parser'), config, root, root / 'parser.log', 5,
                                                     observations=observations)
            self.assertEqual(tuple(captured.report for captured in pinned), reports)
            self.assertEqual(read.call_count, 2)
            self.assertEqual(read.call_args.args[2:5], (reports[0]['chain'],
                              ('segment-first', 'a' * 64, 42, 'first'),
                              ('segment-second', 'b' * 64, 44, 'second')))
            read_single.assert_not_called()

    def test_live_window_reads_both_pins_with_one_request_when_they_share_a_segment(self):
        reports, observations = self.consecutive_reports()
        reports[0].update(checksum=reports[1]['checksum'], commit_id=reports[1]['commit_id'])
        evidence = reports[0]['bank_evidence']
        evidence['archive_checksum'] = reports[1]['checksum']
        reports[0]['bank_evidence_sha256'] = bank.canonical_json_digest(evidence)
        chain = reports[0]['chain']
        checksum = reports[1]['checksum']
        commit_id = reports[1]['commit_id']
        receipt = {'checksum': checksum, 'commit': {'chain': chain, 'bank': {'slot': 44},
                                                    'commit_id': commit_id, 'blockhash': 'second'},
                   'native_refs': [{'filename': 'session-42-1.json', 'blockhash': 'first'}]}
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            config = root / 'config.json'
            config.write_text(json.dumps({'api': {'auth_token': 'test', 'listen': '127.0.0.1:9001'}}))
            with (patch.object(bank, 'capture_process') as process,
                  patch.object(bank, 'capture_receipts', return_value=[(Path('shared'), receipt)]),
                  patch.object(bank, 'read_retained_bank_pair', return_value=list(reports)) as read_pair,
                  patch.object(bank, 'read_retained_bank') as read_single):
                process.return_value.__enter__.return_value.poll.return_value = None
                pinned = bank.capture_sealed_archive(Path('parser'), config, root, root / 'parser.log', 5,
                                                     observations=observations)
            self.assertEqual(tuple(captured.report for captured in pinned), reports)
            self.assertEqual(read_pair.call_count, 1)
            self.assertEqual(read_pair.call_args.args[2:6],
                             (chain, 'shared', checksum, ((42, 'first'), (44, 'second'))))
            read_single.assert_not_called()

    def test_capture_reads_latest_exact_bank_before_stopping_its_parser(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archives = root / 'archives'
            parser = root / 'owner'
            parser.write_text(f'#!{sys.executable}\n' +
                              'import json, pathlib, signal, sys\n'
                              'root = pathlib.Path(sys.argv[2]).parent\n'
                              'def stop(*_):\n'
                              '    (root / "stopped").touch()\n'
                              '    sys.exit(0)\n'
                              'signal.signal(signal.SIGTERM, stop)\n'
                              'stage = root / "staged"\n'
                              'for name, slot in (("z-old", 100), ("a-new", 110)):\n'
                              '    segment = stage / name\n'
                              '    segment.mkdir(parents=True)\n'
                              '    receipt = {"version": 1, "checksum": "a" * 64,\n'
                              '               "commit": {"bank": {"slot": slot}, "chain": "solana:localnet",\n'
                              '                          "blockhash": str(slot), "commit_id": name}}\n'
                              '    (segment / "OWNER_SEGMENT.json").write_text(json.dumps(receipt))\n'
                              'stage.rename(root / "archives")\n'
                              'signal.pause()\n')
            parser.chmod(0o700)
            config = root / 'config.json'
            config.write_text(json.dumps({'api': {'auth_token': 'test-token', 'listen': '127.0.0.1:9001'}}))

            def read(owner_url, token, chain, segment, checksum, slot, blockhash, timeout):
                self.assertFalse((root / 'stopped').exists())
                self.assertEqual((owner_url, token), ('http://127.0.0.1:9001', 'test-token'))
                return self.owner_report(chain, checksum, slot, blockhash, segment)

            with patch.object(bank, 'read_retained_bank', side_effect=read):
                # Discovery includes starting and scheduling the real child process.
                captured = bank.capture_sealed_archive(parser, config, archives, root / 'parser.log', 15)
            self.assertTrue((root / 'stopped').exists())
            self.assertEqual((captured.slot, captured.segment.name, captured.report['commit_id']),
                             (110, 'a-new', 'a-new'))

    def test_live_capture_checks_the_matching_bank_instead_of_the_highest_terminal_slot(self):
        chain, slot, blockhash = 'solana:localnet', 105, 'wanted'
        report = self.owner_report(chain, 'b' * 64, slot, blockhash, 'matching')
        selected = report['bank_evidence']['selected']
        observation = {'snapshot_ref': {'block': selected['block'], 'scope_hash': selected['scope_hash'],
                                        'adapter_set_hash': selected['adapter_set_hash']}}
        high = {'checksum': 'a' * 64,
                'commit': {'chain': chain, 'bank': {'slot': 111}, 'blockhash': 'terminal', 'commit_id': 'ahead'},
                'native_refs': [{'filename': 'session-105-1.json', 'blockhash': 'other-fork'}]}
        matching = {'checksum': 'b' * 64,
                    'commit': {'chain': chain, 'bank': {'slot': 109}, 'blockhash': 'later', 'commit_id': 'matching'},
                    'native_refs': [{'filename': 'session-105-2.json', 'blockhash': blockhash}]}
        requested = []

        def read(*pin):
            requested.append(pin)
            return report

        captured, retry = bank.select_retained_bank(
            [(Path('ahead'), high), (Path('matching'), matching)], [observation], read, set())
        self.assertFalse(retry)
        self.assertEqual(captured.report, report)
        self.assertEqual(requested, [(chain, 'matching', 'b' * 64, slot, blockhash)])

    def test_saved_owner_report_replays_after_archive_expiration_and_hash_check(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            chain = 'solana:localnet'
            source = 'http://source.invalid:9000'
            witness = 'http://witness.invalid:9000'
            checksum = 'a' * 64
            report = self.owner_report(chain, checksum, 42, 'selected', 'commit')
            encoded = json.dumps(report).encode()
            requests = [{'kind': 'EXACT_IN', 'chainKey': chain, 'sellToken': 'A',
                         'buyToken': 'B', 'sellAmount': '10'}]
            (root / 'requests.json').write_text(json.dumps(requests))
            (root / 'config-test.yaml').write_text(json.dumps({'yellowstone': {chain: {'endpoint': source}}}))
            (root / 'owner-bank.json').write_bytes(encoded)
            (root / 'capture.json').write_text(json.dumps({
                'chain': chain, 'source_fingerprint': bank.digest(source.encode()),
                'request_sha256': bank.canonical_json_digest(requests), 'segment': 'expired',
                'owner_report_sha256': bank.digest(encoded), 'archive_checksum': checksum,
                'slot': 42, 'blockhash': 'selected',
            }))
            with (patch.object(bank, 'verify_native_report', return_value={'verification': {'verified': True}}) as verify,
                  patch.object(bank, 'attach_live_archived_comparison'),
                  patch.object(bank, 'attach_quote_replays', side_effect=lambda result, *_args, **_kwargs:
                               result.update(router_offline_quotes={'request_sha256': bank.canonical_json_digest(requests)}))):
                result = bank.replay_native_capture(root, None, witness, Path('router'), Path('router-config'),
                                                    root / 'result')
                self.assertTrue(result['verified'])
                verify.assert_called_once_with(report, checksum, chain, 42, 'selected', witness,
                                               transaction_metadata=True)
                (root / 'owner-bank.json').write_bytes(encoded + b'\n')
                with self.assertRaisesRegex(VerificationError, 'native-capture-owner-report-sha256'):
                    bank.replay_native_capture(root, None, witness, Path('router'), Path('router-config'),
                                               root / 'tampered-result')

    def test_replay_checks_both_saved_owner_reports_after_retention(self):
        reports, observations = self.consecutive_reports()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source, witness = 'http://source.invalid:9000', 'http://witness.invalid:9000'
            chain = reports[0]['chain']
            requests = [{'kind': 'EXACT_IN', 'chainKey': chain, 'sellToken': 'A',
                         'buyToken': 'B', 'sellAmount': '10'}]
            request_digest = bank.canonical_json_digest(requests)
            (root / 'requests.json').write_text(json.dumps(requests))
            (root / 'config-test.yaml').write_text(json.dumps({'yellowstone': {chain: {'endpoint': source}}}))
            pins = []
            owner_file = root / 'owner-bank-predecessor.json'
            for report, file in zip(reports, (owner_file, root / 'owner-bank.json'), strict=True):
                raw = json.dumps(report).encode()
                file.write_bytes(raw)
                block = report['bank_evidence']['selected']['block']
                pins.append(dict(owner_report_sha256=bank.digest(raw), archive_checksum=report['checksum'],
                                 chain=chain, slot=block['number_or_slot'], blockhash=block['hash']))
            capture = dict(pins[1], version=2, source_fingerprint=bank.digest(source.encode()),
                           request_sha256=request_digest, predecessor=pins[0], live_router=True,
                           live_quotes_sha256='f' * 64)
            (root / 'capture.json').write_text(json.dumps(capture))

            def add_live(result, *_args, **_kwargs):
                result.update(live_router_quotes=observations, observed_quote_coverage=[])

            def add_quotes(result, *_args, **_kwargs):
                result.update(router_offline_quotes={'request_sha256': request_digest})

            with (patch.object(bank, 'verify_native_report', side_effect=lambda owner, *_args, **_kwargs:
                               {'verification': {'verified': True}, 'owner_replay': owner}) as verify,
                  patch.object(bank, 'attach_live_archived_comparison', side_effect=add_live),
                  patch.object(bank, 'attach_quote_replays', side_effect=add_quotes)):
                out = root / 'result'
                bank.replay_native_capture(root, None, witness, Path('router'), Path('router-config'), out)
                self.assertEqual([call.args[3] for call in verify.call_args_list], [44, 42])
                evidence = json.loads((out / 'evidence.json').read_text())
                self.assertEqual(evidence['consecutive_predecessor']['owner_replay'], reports[0])
                owner_file.write_bytes(owner_file.read_bytes() + b'\n')
                with self.assertRaisesRegex(VerificationError, 'native-capture-owner-report-sha256'):
                    bank.replay_native_capture(root, None, witness, Path('router'), Path('router-config'), root / 'bad')

    def test_router_replay_binds_the_exact_request_snapshot(self):
        rows = [{'kind': 'EXACT_IN', 'chainKey': 'solana:localnet',
                 'sellToken': 'A', 'buyToken': 'B', 'sellAmount': '10'}]
        proof = {'archive_checksum': 'a' * 64, 'bank_evidence_sha256': 'b' * 64, 'scope_hash': 'c' * 64}
        block = {'chain_key': 'solana:localnet', 'number_or_slot': 42}
        pool = {'pool_id': 'pool', 'protocol': 'raydium-cpmm', 'token0': 'A', 'token1': 'B'}
        report = {'catalog_identity': 'd' * 64,
                  'bank_evidence': {'selected': {'block': block, 'pools': [pool]}}}
        verified = {'verification': proof, 'owner_replay': report}
        result = {'scope': 'OFFLINE_ARCHIVED_SOLANA_BANK_AMOUNT_ESTIMATES', 'evidence_only': True,
                  'confers_readiness': False, 'execution_supported': False, 'block': block,
                  'catalog_identity': report['catalog_identity'], 'request_sha256': bank.canonical_json_digest(rows),
                  'quote_timeout_ms': 1000, 'search_policy_hash': 'e' * 64,
                  'estimates': [dict(rows[0], estimateOnly=True, consumedIn='10', refund='0',
                                     grossBuyAmount='8', quality={'quoteTimeoutMs': 1000},
                                     routes=[{'amount_in': '10', 'amount_out': '8', 'path': {
                                         'tokens': ['A', 'B'], 'edges': [
                                             {'pool_id': 'pool', 'protocol': 'raydium-cpmm',
                                              'to': 'B', 'zero_for_one': True}]}}])], **proof}
        out_request = dict(rows[0], kind='EXACT_OUT', buyAmount='7', maxSellAmount='12')
        del out_request['sellAmount']
        rows.append(out_request)
        out_route = dict(result['estimates'][0]['routes'][0]['path'], amount_in='10',
                         amount_out='8', target_output='7', amounts=['10', '8'])
        result['estimates'].append(dict(out_request, estimateOnly=True, requiredSellAmount='10',
                                        minBuyAmount='7', grossBuyAmount='8', outputSurplus='1',
                                        unusedInputBudget='2', quality={'quoteTimeoutMs': 1000},
                                        routes=[out_route]))
        result['request_sha256'] = bank.canonical_json_digest(rows)
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / 'requests.json'
            source.write_text(json.dumps(rows))

            def child(command, *_):
                copied = Path(command[command.index('--requests') + 1])
                self.assertNotEqual(copied, source)
                self.assertEqual(json.loads(copied.read_text()), rows)
                return result

            with patch.object(bank, 'read_replay_json', side_effect=child):
                args = (Path('router'), Path('router-config.json'), source, verified)
                self.assertEqual(bank.replay_archived_quotes(*args)['request_sha256'], result['request_sha256'])
                result['estimates'][0]['routes'][0]['amount_out'] = '9'
                with self.assertRaisesRegex(VerificationError, 'historical-router-replay-route-amounts'):
                    bank.replay_archived_quotes(*args)
                result['estimates'][0]['routes'][0]['amount_out'] = '8'
                out_route['amounts'][-1] = '7'
                with self.assertRaisesRegex(VerificationError, 'historical-router-replay-hop-amounts'):
                    bank.replay_archived_quotes(*args)
                out_route['amounts'][-1] = '8'
                result['request_sha256'] = '0' * 64
                with self.assertRaisesRegex(VerificationError, 'historical-router-replay-binding'):
                    bank.replay_archived_quotes(*args)

    def test_archived_account_bytes_are_bound_to_native_write(self):
        address = bytes([1]) * 32
        owner = bytes([2]) * 32
        signature = bytes([3]) * 64
        data = b'\x00native\x00'
        key = b58encode(address)
        account = {'owner': b58encode(owner), 'lamports': 11, 'executable': False,
                   'rentEpoch': 12, 'data': [base64.b64encode(data).decode(), 'base64']}
        preimage = (b'xone/solana/account-v1\0' + struct.pack('>QQ', 8, 90) + address + owner
                    + struct.pack('>QBBQQQ', 11, 0, 1, 12, 13, len(data)) + data + b'\x01' + signature)
        row = {'account': account, 'write_bank': {'slot': 8, 'bank_id': 90}, 'write_version': 13,
               'is_startup': True, 'transaction_signature': b58encode(signature),
               'account_sha256': bank.digest(preimage)}
        selected = {'bank': {'slot': 9, 'bank_id': 91}, 'accounts': {key: row}}
        self.assertEqual(bank.archived_account_map(selected), {key: account})
        row['write_version'] += 1
        with self.assertRaisesRegex(VerificationError, 'historical-native-account-fingerprint'):
            bank.archived_account_map(selected)
        row['write_version'] -= 1
        account['data'][0] = base64.b64encode(data + b'X').decode()
        with self.assertRaisesRegex(VerificationError, 'historical-native-account-fingerprint'):
            bank.archived_account_map(selected)

    def test_archive_bank_matches_finalized_header_and_ordered_primary_signatures(self):
        chain, slot = 'solana:localnet', 105
        genesis, blockhash, parent = (b58encode(bytes([i]) * 32) for i in (1, 2, 3))
        signatures = [b58encode(bytes([i]) * 64) for i in (4, 5)]
        checksum, catalog = '1' * 64, '2' * 64
        selected = {'bank': {'slot': slot}, 'parent_bank': {'slot': slot - 1},
                    'block': {'chain_key': chain, 'number_or_slot': slot, 'hash': blockhash,
                              'parent_hash': parent, 'timestamp_ms': 100001},
                    'scope_hash': '3' * 64, 'pools': [{'pool_id': 'fixture'}], 'accounts': {'fixture': {}},
                    'transactions': [{'index': i, 'signature': s} for i, s in enumerate(signatures)]}
        evidence = {'archive_checksum': checksum, 'catalog_identity': catalog, 'genesis_hash': genesis, 'selected': selected}
        report = {'scope': 'offline-native-wal-segment', 'evidence_only': True, 'checksum': checksum,
                  'chain': chain, 'catalog_identity': catalog, 'bank_evidence': evidence,
                  'bank_evidence_sha256': bank.digest(json.dumps(evidence, sort_keys=True, separators=(',', ':')).encode())}

        def record(method, params, result):
            response = {'id': 1, 'jsonrpc': '2.0', 'result': result}
            raw = json.dumps(response).encode()
            return {'method': method, 'params': params, 'http_status': 200, 'response': response,
                    'raw_response_sha256': bank.digest(raw), 'raw_response_base64': base64.b64encode(raw).decode()}

        genesis_record = record('getGenesisHash', [], genesis)
        header = {'blockhash': blockhash, 'previousBlockhash': parent, 'parentSlot': slot - 1,
                  'blockTime': 100, 'signatures': signatures}
        params = bank.archive_signature_params(slot)
        def verify(value):
            return bank.verify_archived_bank_witness(report, checksum, chain, slot, blockhash,
                                                     genesis_record, record('getBlock', params, value))
        self.assertEqual(verify(header)['ordered_primary_signatures'], 2)
        with self.assertRaisesRegex(VerificationError, 'historical-bank-witness-transactions'):
            verify(dict(header, signatures=list(reversed(signatures))))
        with self.assertRaisesRegex(VerificationError, 'historical-bank-witness-header'):
            verify(dict(header, previousBlockhash=blockhash))

        def instruction_error(index, code):
            return {'InstructionError': [index, {'Custom': code}]}

        expected = instruction_error(0, 1)
        instruction = {'programIdIndex': 1, 'accounts': [0], 'data': ''}
        witness_transactions = []
        for i, row in enumerate(selected['transactions']):
            signed = {'signatures': [row['signature']], 'message': {
                'header': {'numRequiredSignatures': 1, 'numReadonlySignedAccounts': 0,
                           'numReadonlyUnsignedAccounts': 1},
                'accountKeys': [genesis, parent], 'recentBlockhash': parent,
                'instructions': [instruction, instruction],
            }}
            error = expected if i == 0 else None
            meta = {'fee': 5000, 'preBalances': [10000, 0], 'postBalances': [5000, 0],
                    'err': error, 'status': {'Err': error} if error else {'Ok': None}}
            row.update(failed=error is not None, error=error, fee_lamports=5000,
                       compute_units_consumed=None, cost_units=None, instruction_count=2,
                       inner_instruction_count=0,
                       projection_sha256=bank.rpc_transaction_projection_sha256(signed, meta, 'legacy'))
            witness_transactions.append({'transaction': signed, 'meta': meta, 'version': 'legacy'})
        full_header = dict(header, transactions=witness_transactions)
        full_params = bank.archive_signature_params(slot, True)

        def verify_full(block_record):
            report['bank_evidence_sha256'] = bank.canonical_json_digest(evidence)
            return bank.verify_archived_bank_witness(report, checksum, chain, slot, blockhash,
                                                     genesis_record, block_record, transaction_metadata=True)

        self.assertTrue(verify_full(record('getBlock', full_params, full_header))['transaction_metadata_verified'])
        meta = witness_transactions[0]['meta']
        for error in (instruction_error(1, 1), instruction_error(0, 2), instruction_error(0, True)):
            meta.update(err=error, status={'Err': error})
            with self.assertRaisesRegex(VerificationError, 'historical-bank-witness-transaction-error'):
                verify_full(record('getBlock', full_params, full_header))
        substituted = record('getBlock', full_params, full_header)
        meta.update(err=expected, status={'Err': expected})
        with self.assertRaisesRegex(VerificationError, 'rpc-parsed-response-substitution'):
            verify_full(substituted)
        selected['transactions'][1].pop('error')
        with self.assertRaisesRegex(VerificationError, 'historical-bank-witness-transaction-error'):
            verify_full(record('getBlock', full_params, full_header))
        report['bank_evidence_sha256'] = bank.canonical_json_digest(evidence)
        self.assertEqual(verify(header)['ordered_primary_signatures'], 2)
        selected['accounts'].clear()
        with self.assertRaisesRegex(VerificationError, 'historical-bank-evidence-binding'):
            verify(header)


class RecapturedBankTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        def open_archive(name, digest):
            path = bank.BASE / 'evidence' / name
            bank.require(bank.digest(path.read_bytes()) == digest, 'recapture-archive-hash')
            archive = tarfile.open(path, 'r:gz')
            cls.addClassCleanup(archive.close)
            return archive

        cls.snapshot = open_archive('solana-bank-recapture-2026-11-28.tar.gz',
                                    '22f4bc4c5f749078a3e47276b8237bcef3761385406066c226408bebb2f6d4aa')
        deployments = open_archive('eight-chain-deployments-2026-11-28.tar.gz',
                                   'd7dfea4ce9388f7be14c7555501b72577486f31a525a17e45ea03eec1e419b23')
        directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(directory.cleanup)
        cls.catalog = Path(directory.name) / 'catalog.json'
        member = bank.BASE.relative_to(bank.ROOT) / 'recapture-2026-11-28.JK5g7GVQ/catalog.json'
        with deployments.extractfile(member.as_posix()) as source:
            cls.catalog.write_bytes(source.read())

        def read_reference(ref):
            raw = cls.snapshot_bytes(Path(ref['path']))
            bank.require(bank.digest(raw) == ref['sha256'] and len(raw) == ref['bytes'], 'recapture-member-hash')
            return json.loads(raw)

        loader = patch.object(bank, 'load_reference', read_reference)
        loader.start()
        cls.addClassCleanup(loader.stop)

    @classmethod
    def snapshot_bytes(cls, path):
        with cls.snapshot.extractfile(path.as_posix()) as member:
            return member.read()

    def recaptured(self, path):
        return json.loads(self.snapshot_bytes(RECAPTURE / path))


def token(amount=100,owner=bytes([2])*32,mint=bytes([1])*32):
    raw=bytearray(165);raw[:32]=mint;raw[32:64]=owner;struct.pack_into('<Q',raw,64,amount);raw[108]=1
    return {'owner':bank.TOKEN,'executable':False,'data':[base64.b64encode(raw).decode(),'base64']}


class TokenAccountTests(unittest.TestCase):
    def test_raw_balance_and_owner_are_decoded(self):
        a=bank.decode_token_account(token())
        self.assertEqual(a['amount'],100);self.assertEqual(a['owner'],b58encode(bytes([2])*32))

    def test_foreign_account_owner_is_rejected(self):
        a=token();a['owner']='11111111111111111111111111111111'
        with self.assertRaises(VerificationError):bank.decode_token_account(a)

    def test_frozen_account_is_rejected(self):
        a=token();raw=bytearray(base64.b64decode(a['data'][0]));raw[108]=2;a['data'][0]=base64.b64encode(raw).decode()
        with self.assertRaises(VerificationError):bank.decode_token_account(a)

    def test_truncated_account_is_rejected(self):
        a=token();a['data'][0]=base64.b64encode(bytes(72)).decode()
        with self.assertRaises(VerificationError):bank.decode_token_account(a)

    def test_native_rpc_write_is_never_allowed(self):
        with self.assertRaises(VerificationError):bank.rpc_read('https://api.mainnet-beta.solana.com','sendTransaction',[])

    def test_empty_capture_is_not_executable(self):
        with self.assertRaises(VerificationError):bank.validate_capture({'passed':True,'historical_original_bank_verified':True})

    def test_cli_relative_file_reference_is_resolved(self):
        p=Path(__file__).resolve().relative_to(bank.ROOT)
        self.assertEqual(bank.reference(p)['path'],str(p))

    def test_recorded_http_body_must_equal_parsed_response(self):
        record={'raw_response_base64':base64.b64encode(b'{"result":1}').decode(),'raw_response_sha256':bank.digest(b'{"result":1}'),'response':{'result':2}}
        with self.assertRaises(VerificationError):bank.verify_rpc_record(record)

    def test_recorded_http_body_hash_is_checked(self):
        raw=b'{"result":1}'
        record={'raw_response_base64':base64.b64encode(raw).decode(),'raw_response_sha256':'0'*64,'response':{'result':1}}
        with self.assertRaises(VerificationError):bank.verify_rpc_record(record)

    def test_native_runtime_pin_cannot_be_forged(self):
        lock_path=bank.BASE/'solana-rebuild/runtime-lock.json'
        if not lock_path.exists():self.skipTest('local runtime acquisition required')
        lock=json.loads(lock_path.read_text());lock['files'][0]['sha256']='0'*64
        with self.assertRaises(VerificationError):bank.verify_runtime_lock(lock)

    def test_raw_clock_encoding(self):
        data=struct.pack('<QqQQq',123,1000,2,3,1010)
        self.assertEqual(bank.decode_clock(data),{'slot':123,'epoch_start_timestamp':1000,'epoch':2,'leader_schedule_epoch':3,'unix_timestamp':1010})
        with self.assertRaises(VerificationError):bank.decode_clock(data[:32])


class OriginalTokenBindingTests(RecapturedBankTests):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        manifest = json.loads(cls.snapshot_bytes(RECAPTURE / 'cpmm-sourcebank-correct/sourcebank.json'))
        cls.mapping, binding, _ = bank.validate_capture(manifest, catalog=cls.catalog)
        cls.slot = binding['observed_context_slot']
        cls.pd=bank.b58encode(bank.account_bytes(cls.mapping[bank.TOKEN])[4:])

    def test_actual_token_payload_is_full_original_ELF(self):
        raw=bank.program_payload(bank.TOKEN,self.mapping,self.slot)
        self.assertEqual(bank.digest(raw),'8190d3f7ceb6cb7a7a8d8924bff89f9f611e15ce1f806f2b6237f3311a98f697')

    def test_wrong_programdata_owner_is_rejected(self):
        mapping=copy.deepcopy(self.mapping);mapping[self.pd]['owner']=bank.TOKEN
        with self.assertRaises(VerificationError):bank.program_payload(bank.TOKEN,mapping,self.slot)

    def test_executable_programdata_is_rejected(self):
        mapping=copy.deepcopy(self.mapping);mapping[self.pd]['executable']=True
        with self.assertRaises(VerificationError):bank.program_payload(bank.TOKEN,mapping,self.slot)

    def test_upgrade_after_bank_is_rejected(self):
        mapping=copy.deepcopy(self.mapping);raw=bytearray(bank.account_bytes(mapping[self.pd]));raw[4:12]=(self.slot+1).to_bytes(8,'little');mapping[self.pd]['data'][0]=base64.b64encode(raw).decode()
        with self.assertRaises(VerificationError):bank.program_payload(bank.TOKEN,mapping,self.slot)

    def test_forged_program_pointer_is_rejected(self):
        mapping=copy.deepcopy(self.mapping);raw=bytearray(bank.account_bytes(mapping[bank.TOKEN]));raw[4:]=bytes(32);mapping[bank.TOKEN]['data'][0]=base64.b64encode(raw).decode()
        with self.assertRaises(VerificationError):bank.program_payload(bank.TOKEN,mapping,self.slot)

@unittest.skipUnless(bank.DEPS.is_dir(), 'workspace-local solders runtime must be acquired for native replay')
class ActualDeployedSBFReplayTests(RecapturedBankTests):
    def test_saved_execution_is_verified_by_a_fresh_native_replay(self):
        manifest = self.recaptured('cpmm-sourcebank-correct/sourcebank.json')
        evidence = self.recaptured('cpmm-native-execution.json')
        self.assertTrue(bank.verify_saved_execution(manifest, evidence, catalog=self.catalog)['verified'])
        evidence['cases'][1]['net_recipient_raw_delta']+=1
        with self.assertRaises(VerificationError):
            bank.verify_saved_execution(manifest, evidence, catalog=self.catalog)

    def test_selected_minimum_is_encoded_and_quantities_are_separate(self):
        manifest = self.recaptured('cpmm-sourcebank-correct/sourcebank.json')
        reference = self.recaptured('cpmm-native-execution.json')
        minimum = reference['cases'][1]['net_recipient_raw_delta'] * 9950 // 10000
        replay = bank.run_native(manifest, minimum_amount_out=minimum, catalog=self.catalog)
        data=base64.b64decode(replay['cases'][1]['instruction_data_base64'])
        self.assertEqual(int.from_bytes(data[16:24],'little'),minimum)
        quantities=bank.execution_quantities(manifest,replay)
        self.assertEqual(quantities['pool_gross'], 70086)
        self.assertEqual(quantities['recipient_token_delta'], 70086)
        self.assertIsNone(quantities['after_chain_fees'])

    def test_three_selected_quantity_ABI_replays_preserve_reference_token_deltas(self):
        for label,folder in [('cpmm','cpmm-sourcebank-correct'),('clmm','clmm-sourcebank'),('orca','orca-sourcebank')]:
            with self.subTest(program=label):
                manifest = self.recaptured(f'{folder}/sourcebank.json')
                reference = self.recaptured(f'{label}-native-execution.json')
                pool = manifest['pool']
                row = manifest['catalog_row']
                block = bank.load_reference(manifest['block'])['response']['result']
                selection={'plan_hash':'unit-only-selection-not-normal-Router-evidence','pool':pool['pool'],'program':row['address'],'programdata':row['upgrade']['programdata'],'upgrade_slot':row['upgrade']['slot'],'full_payload_sha256':row['runtime']['sha256'],'sourcebank_slot':reference['clock']['slot'],'blockhash':block['blockhash'],'caller':reference['payer'],'recipient':reference['recipient'],'mint_in':pool['mint_a'],'mint_out':pool['mint_b'],'zero_for_one':True,'amount_in':1000000,'minimum_amount_out':reference['cases'][1]['net_recipient_raw_delta']*9950//10000,'production_instruction_provided':False}
                replay = bank.replay_selected_quantities(manifest, selection, catalog=self.catalog)
                self.assertTrue(replay['selected_quantities_native_execution_succeeded'])
                self.assertFalse(replay['production_router_instruction_execution_verified'])
                self.assertIn('caller-supplied',replay['selection_origin_authority'])
                self.assertEqual(replay['quantities']['recipient_token_delta'],reference['cases'][1]['net_recipient_raw_delta'])
                self.assertEqual(replay['execution']['clock'],reference['clock'])
                bad=copy.deepcopy(selection);bad['sourcebank_slot']+=1
                with self.assertRaises(VerificationError):
                    bank.replay_selected_quantities(manifest, bad, catalog=self.catalog)

    def test_three_actual_programs_replay_offline_with_distinct_net_recipient(self):
        cases = [('cpmm', 'cpmm-sourcebank-correct', 70086, 14090976),
                 ('clmm', 'clmm-sourcebank', 70255, 14222384),
                 ('orca', 'orca-sourcebank', 70241, 14225168)]
        for label, folder, forward, reverse in cases:
            manifest = self.recaptured(f'{folder}/sourcebank.json')
            for a_to_b, expected in ((True, forward), (False, reverse)):
                with self.subTest(program=label, a_to_b=a_to_b):
                    result = bank.run_native(manifest, a_to_b=a_to_b, catalog=self.catalog)
                    self.assertTrue(result['controlled_net_recipient_verified'])
                    self.assertTrue(result['original_token_cpi_observed'])
                    self.assertTrue(result['recipient_is_distinct_from_payer'])
                    self.assertFalse(result['historical_original_bank_verified'])
                    self.assertEqual(result['cases'][0]['net_recipient_raw_delta'],0)
                    self.assertTrue(result['cases'][0]['all_tracked_accounts_unchanged'])
                    self.assertEqual(result['cases'][1]['net_recipient_raw_delta'],expected)
                    self.assertEqual(result['loaded_programs'][0]['payload_sha256'],manifest['catalog_row']['runtime']['sha256'])

    def test_three_actual_programs_replay_exact_out_in_both_directions(self):
        cases = [('cpmm-sourcebank-correct', 213949, 1059),
                 ('clmm-sourcebank', 213508, 1056),
                 ('orca-sourcebank', 213549, 1056)]
        for folder, forward, reverse in cases:
            manifest = self.recaptured(f'{folder}/sourcebank.json')
            for a_to_b, required in ((True, forward), (False, reverse)):
                with self.subTest(program=folder, a_to_b=a_to_b):
                    result = bank.run_native(manifest, a_to_b=a_to_b, exact_out=15000, catalog=self.catalog)
                    self.assertTrue(result['controlled_net_recipient_verified'])
                    rejected, successful = result['cases']
                    self.assertTrue(rejected['all_tracked_accounts_unchanged'])
                    self.assertEqual(successful['net_recipient_raw_delta'], 15000)
                    self.assertEqual(successful['required_input_raw'], required)

if __name__=='__main__':unittest.main()
