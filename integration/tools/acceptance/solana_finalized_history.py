"""Bounded live acceptance for archived Solana finalized transaction pages."""
import base64
from contextlib import contextmanager
from datetime import datetime, timezone
from email.utils import parsedate_to_datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import re
import threading
import time
from urllib.error import HTTPError

from r01_public_catalog_solana_bank import rpc_read, rpc_transaction_projection_sha256
from r01_public_catalog_solana_rebuild import canonical_json_digest, digest, require

PAGE_BYTES = 16 << 20
MANIFEST_BYTES = 4096
ARCHIVE_BYTES = 256 << 20
CAPACITY_ARCHIVE_BYTES = 8 << 30
ARCHIVE_PATH = re.compile(r'/solana-history/v1/([0-9a-f]{64})/(page|manifest)\.json')


@contextmanager
def serve_archive(root, token, *, max_bytes=ARCHIVE_BYTES):
    lock = threading.Lock()
    stored_bytes = 0

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def object_path(self):
            if self.headers.get('Authorization') != 'Bearer ' + token:
                self.send_error(401)
                return None
            match = ARCHIVE_PATH.fullmatch(self.path)
            if match is None:
                self.send_error(404)
                return None
            return root / match[1] / (match[2] + '.json')

        def do_GET(self):
            path = self.object_path()
            if path is None:
                return
            with lock:
                data = path.read_bytes() if path.is_file() else None
            if data is None:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header('Content-Length', str(len(data)))
            self.send_header('Content-Type', 'application/json')
            self.end_headers()
            try:
                self.wfile.write(data)
            except (BrokenPipeError, ConnectionResetError):
                return

        def do_PUT(self):
            nonlocal stored_bytes
            path = self.object_path()
            if path is None:
                return
            if self.headers.get('If-None-Match') != '*':
                self.send_error(428)
                return
            limit = PAGE_BYTES if path.name == 'page.json' else MANIFEST_BYTES
            length = self.headers.get('Content-Length', '')
            if not length.isascii() or not length.isdecimal() or len(length) > 8:
                self.send_error(400)
                return
            length = int(length)
            if not 0 < length <= limit:
                self.send_error(413)
                return
            data = self.rfile.read(length)
            if len(data) != length or (path.name == 'page.json' and digest(data) != path.parent.name):
                self.send_error(400)
                return
            with lock:
                if path.exists():
                    self.send_error(412)
                    return
                if stored_bytes + length > max_bytes:
                    self.send_error(507)
                    return
                path.parent.mkdir(parents=True, exist_ok=True)
                staged = path.with_suffix('.tmp')
                with staged.open('xb') as output:
                    output.write(data)
                    output.flush()
                    os.fsync(output.fileno())
                staged.replace(path)
                stored_bytes += length
            self.send_response(201)
            self.send_header('Content-Length', '0')
            self.end_headers()

    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f'http://127.0.0.1:{server.server_port}'
        finally:
            server.shutdown()
            thread.join()


def rpc_result(reply):
    require(isinstance(reply, dict) and reply.get('jsonrpc') == '2.0'
            and type(reply.get('id')) is int and reply['id'] == 1
            and reply.get('error') is None and reply.get('result') is not None,
            'live-history-rpc-reply')
    return reply['result']


def read_witness_record(endpoint, method, params):
    deadline = time.monotonic() + 45
    for attempt in range(3):
        remaining = deadline - time.monotonic()
        require(remaining > 0, 'live-history-witness-deadline')
        try:
            result = rpc_read(endpoint, method, params, timeout=remaining)
        except HTTPError as error:
            retry_after = error.headers.get('Retry-After', '').strip() if error.headers is not None else ''
            error.close()
            if error.code not in (429, 500, 503) or attempt == 2:
                raise
            delay = 2 ** attempt
            try:
                if retry_after.isascii() and retry_after.isdecimal():
                    delay = int(retry_after)
                elif retry_after:
                    date = parsedate_to_datetime(retry_after)
                    if date.tzinfo is None:
                        date = date.replace(tzinfo=timezone.utc)
                    delay = max(0, (date - datetime.now(timezone.utc)).total_seconds())
            except (ValueError, OverflowError):
                pass
            if delay >= deadline - time.monotonic():
                raise
            time.sleep(delay)
        else:
            return result


def read_witness(endpoint, method, params):
    return rpc_result(read_witness_record(endpoint, method, params)['response'])


def verify_transaction_metadata(archived, observed):
    archived_meta, observed_meta = archived['meta'], observed['meta']
    require('err' in archived_meta and 'err' in observed_meta
            and type(archived_meta.get('fee')) is int and archived_meta['fee'] >= 0,
            'live-history-witness-transaction-metadata')
    require(canonical_json_digest(archived_meta['err']) == canonical_json_digest(observed_meta['err']),
            'live-history-witness-transaction-error')
    for field in ('fee', 'computeUnitsConsumed', 'costUnits'):
        expected, actual = archived_meta.get(field), observed_meta.get(field)
        require(type(expected) is type(actual) and expected == actual,
                'live-history-witness-transaction-metadata')
    for metadata in (archived_meta, observed_meta):
        error = metadata['err']
        expected_status = {'Ok': None} if error is None else {'Err': error}
        require(canonical_json_digest(metadata.get('status', expected_status)) == canonical_json_digest(expected_status),
                'live-history-witness-transaction-status')
    # Older history pages may have used an RPC request without a version ceiling.
    archived_digest = rpc_transaction_projection_sha256(
        archived['transaction'], archived_meta, archived.get('version', 'legacy'))
    observed_digest = rpc_transaction_projection_sha256(
        observed['transaction'], observed_meta, observed.get('version'))
    require(archived_digest == observed_digest, 'live-history-witness-transaction-projection')


def witness_page(page, endpoint, *, transaction_metadata=False):
    def read(method, params):
        return read_witness(endpoint, method, params)

    def identity(block):
        return block['blockhash'], block['parentSlot'], block['previousBlockhash']

    def check_header_observations(archived, witness):
        for field in ('blockTime', 'blockHeight'):
            expected = archived.get(field)
            if expected is not None:
                require(type(expected) is int and type(witness.get(field)) is int
                        and witness[field] == expected, 'live-history-witness-block-metadata')

    def block_params(slot, details):
        return [slot, {'encoding': 'json', 'transactionDetails': details, 'rewards': False,
                       'commitment': 'finalized', 'maxSupportedTransactionVersion': 1}]

    head = page['head']
    bound = read('getBlock', block_params(head['slot'], 'none'))
    require(bound['blockhash'] == head['hash'] and bound['previousBlockhash'] == head['parent_hash']
            and bound['blockTime'] * 1000 == head['timestamp_ms'], 'live-history-witness-head')
    listed = read('getBlocks', [page['from'], page['to'], {'commitment': 'finalized'}])
    produced = page['produced']
    require(listed == [entry['slot'] for entry in produced], 'live-history-witness-enumeration')
    for previous, following in zip(produced, produced[1:]):
        require((following['parent_slot'], following['parent_hash']) == (previous['slot'], previous['hash']),
                'live-history-witness-parent-chain')
    receipts = {}
    successor = None
    boundary_headers = {}
    for receipt in page['raw']:
        if receipt['method'] == 'getBlocksWithLimit':
            params = [page['to'] + 1, 1, {'commitment': 'finalized'}]
            require(successor is None and receipt['params'] == params, 'live-history-witness-successor-query')
            archived = rpc_result(json.loads(base64.b64decode(receipt['response'], validate=True)))
            require(isinstance(archived, list) and len(archived) == 1 and type(archived[0]) is int
                    and page['to'] < archived[0] <= head['slot']
                    and read('getBlocksWithLimit', params) == archived,
                    'live-history-witness-successor-enumeration')
            successor = archived[0]
            continue
        if receipt['method'] != 'getBlock':
            continue
        slot, options = receipt['params']
        details = options['transactionDetails']
        if details == 'none' and page['to'] < slot < head['slot']:
            require(slot not in boundary_headers and options['commitment'] == 'finalized',
                    'live-history-witness-successor-header')
            boundary_headers[slot] = rpc_result(json.loads(base64.b64decode(receipt['response'], validate=True)))
        if details not in ('full', 'signatures'):
            continue
        key = (slot, details)
        require(key not in receipts and options['commitment'] == 'finalized',
                'live-history-duplicate-or-unfinalized-receipt')
        receipts[key] = rpc_result(json.loads(base64.b64decode(receipt['response'], validate=True)))
    require(set(receipts) == {(slot, detail) for slot in listed for detail in ('full', 'signatures')},
            'live-history-receipt-coverage')
    evidence = []
    for entry in produced:
        slot = entry['slot']
        full = receipts[slot, 'full']
        signatures = receipts[slot, 'signatures']
        if transaction_metadata:
            witness_record = read_witness_record(endpoint, 'getBlock', block_params(slot, 'full'))
            witness = rpc_result(witness_record['response'])
        else:
            witness = read('getBlock', block_params(slot, 'signatures'))
        require(identity(full) == identity(signatures) == identity(witness)
                == (entry['hash'], entry['parent_slot'], entry['parent_hash']),
                'live-history-witness-block')
        check_header_observations(full, signatures)
        check_header_observations(full, witness)
        transactions = full['transactions']
        primary = [tx['transaction']['signatures'][0] for tx in transactions]
        witnessed = ([tx['transaction']['signatures'][0] for tx in witness['transactions']]
                     if transaction_metadata else witness['signatures'])
        require(primary == signatures['signatures'] == witnessed
                and len(primary) == len(set(primary)), 'live-history-witness-signatures')
        result = {'slot': slot, 'hash': entry['hash'], 'transactions': len(primary)}
        if transaction_metadata:
            for archived, observed in zip(transactions, witness['transactions'], strict=True):
                verify_transaction_metadata(archived, observed)
            result['transaction_metadata_verified'] = True
            result['transaction_witness_response_sha256'] = witness_record['raw_response_sha256']
        evidence.append(result)
    following = None
    if successor is not None and successor != head['slot']:
        require(set(boundary_headers) == {successor}, 'live-history-witness-successor-header')
        following = read('getBlock', block_params(successor, 'none'))
        archived = boundary_headers[successor]
        require(identity(following) == identity(archived), 'live-history-witness-successor-header')
        check_header_observations(archived, following)
    elif successor is not None or bound['parentSlot'] <= page['to']:
        following = bound
    if following is not None:
        parent = following['parentSlot']
        require((parent, following['previousBlockhash']) == (produced[-1]['slot'], produced[-1]['hash'])
                if produced else parent < page['from'], 'live-history-witness-successor-parent')
    return evidence


def archive_prefix(root, queue, start, count):
    manifests = {}
    for path in root.glob('*/manifest.json'):
        raw = path.read_bytes()
        manifest = json.loads(raw)
        if manifest['dataset'] == queue['dataset'] and manifest['canonical_revision'] == queue['canonical_revision']:
            require(manifest['from'] not in manifests, 'live-history-archive-duplicate')
            manifests[manifest['from']] = (path, raw, manifest)
    prefix = []
    cursor = start
    for _ in range(count):
        if cursor not in manifests:
            break
        record = manifests[cursor]
        manifest = record[2]
        end = manifest['to']
        require(cursor <= end < cursor + queue['limits']['page_slots'], 'live-history-archive-width')
        prefix.append(record)
        cursor = end + 1
    return prefix


def verify_archived_pages(root, archive_url, receipt_for, queue, start, count, endpoint, *, transaction_metadata=False):
    genesis = read_witness(endpoint, 'getGenesisHash', [])
    require(genesis == queue['dataset']['genesis_hash'], 'live-history-witness-genesis')
    prefix = archive_prefix(root, queue, start, count)
    require(len(prefix) == count, 'live-history-archive-gap')
    pages = []
    for path, manifest_raw, manifest in prefix:
        first, end = manifest['from'], manifest['to']
        receipt = receipt_for(first, end)
        page_raw = path.with_name('page.json').read_bytes()
        page_sha = digest(page_raw)
        archive = f'{archive_url}/solana-history/v1/{page_sha}'
        require(isinstance(receipt, dict) and receipt['manifest'] == manifest and manifest['version'] == 1
                and manifest['page_sha256'] == page_sha == path.parent.name
                and manifest['page_bytes'] == len(page_raw)
                and receipt['manifest_sha256'] == digest(manifest_raw)
                and receipt['page_url'] == archive + '/page.json'
                and receipt['manifest_url'] == archive + '/manifest.json', 'live-history-archive-receipt')
        page = json.loads(page_raw)
        require(page['from'] == first and page['to'] == end and page['dataset'] == queue['dataset']
                and page['canonical_revision'] == queue['canonical_revision']
                and page['historical_accounts_complete'] is False
                and page['verification'] == 'PUBLIC_RPC_FINALIZED_TRANSACTIONS_META_SIGNATURES_RAW_V2',
                'live-history-archive-page')
        pages.append({'from': first, 'to': end, 'bytes': len(page_raw), 'sha256': page_sha,
                      'manifest_sha256': receipt['manifest_sha256'],
                      'canonical_revision': manifest['canonical_revision'],
                      'rpc_source_fingerprint': page['rpc_source_fingerprint'],
                      'produced': witness_page(page, endpoint, transaction_metadata=transaction_metadata)})
    return pages
