"""HaDM beta feedback inbox. Bind locally behind an HTTPS reverse proxy."""
import argparse
from contextlib import closing
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
import sqlite3
import uuid

MAX_BYTES = 16384
ORIGINS = ('http://tauri.localhost', 'https://tauri.localhost')
TOPICS = ('downloadIssue', 'browserIssue', 'mediaIssue', 'otherIssue', 'suggestion')


def require(ok):
    if not ok:
        raise ValueError('invalid report')


def valid_code(code):
    return isinstance(code, str) and re.fullmatch('[A-Z][A-Z0-9_]{0,63}', code)


def parse_report(raw):
    require(0 < len(raw) <= MAX_BYTES)
    data = json.loads(raw.decode('utf-8-sig'))
    require(isinstance(data, dict) and data.keys() <= {
        'schema', 'id', 'version', 'kind', 'message', 'contact', 'diagnostics'
    })
    require(type(data['schema']) is int and data['schema'] == 1)
    require(isinstance(data['id'], str) and str(uuid.UUID(data['id'], version=4)) == data['id'])
    require(re.fullmatch(r'\d{1,6}\.\d{1,6}\.\d{1,6}', data['version']))
    require(data['kind'] in TOPICS)
    require(isinstance(data['message'], str) and len(data['message']) <= 1200)
    contact = data.get('contact', '')
    require(isinstance(contact, str) and len(contact) <= 120)
    if 'diagnostics' in data:
        diag = data['diagnostics']
        require(isinstance(diag, dict) and diag.keys() == {'daemonReady', 'browserConnected', 'lastError', 'failures'})
        require(isinstance(diag['daemonReady'], bool) and isinstance(diag['browserConnected'], bool))
        require(diag['lastError'] is None or valid_code(diag['lastError']))
        require(isinstance(diag['failures'], list) and len(diag['failures']) <= 5)
        for item in diag['failures']:
            require(isinstance(item, dict) and item.keys() == {'type', 'code', 'retryable'})
            require(item['type'] in ('http', 'media_hls', 'media_dash', 'bittorrent', 'other'))
            require(valid_code(item['code']) and isinstance(item['retryable'], bool))
        require(data['message'].strip() or diag['lastError'] or diag['failures'])
    else:
        require(data['message'].strip())
    return data


def store(db_path, raw):
    report = parse_report(raw)
    content = json.dumps(report, sort_keys=True, ensure_ascii=False)
    with closing(sqlite3.connect(db_path)) as db, db:
        db.execute('''CREATE TABLE IF NOT EXISTS reports (
            id TEXT PRIMARY KEY, received TEXT DEFAULT CURRENT_TIMESTAMP, report TEXT NOT NULL)''')
        db.execute('INSERT OR IGNORE INTO reports(id, report) VALUES (?,?)', (report['id'], content))
        saved, = db.execute('SELECT report FROM reports WHERE id=?', (report['id'],)).fetchone()
        require(saved == content)
    return report['id']


class Inbox(BaseHTTPRequestHandler):
    def setup(self):
        super().setup()
        self.connection.settimeout(10)

    def log_message(self, *args):
        # Keep connection metadata and request bodies out of application logs.
        pass

    def reply(self, status, payload=None):
        raw = json.dumps(payload).encode() if payload else b''
        self.send_response(status)
        origin = self.headers.get('Origin')
        if origin in ORIGINS:
            self.send_header('Access-Control-Allow-Origin', origin)
            self.send_header('Vary', 'Origin')
            self.send_header('Access-Control-Allow-Methods', 'POST')
            self.send_header('Access-Control-Allow-Headers', 'Content-Type')
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_OPTIONS(self):
        self.reply(204 if self.path == '/v1/feedback' else 404)

    def do_POST(self):
        if self.path != '/v1/feedback':
            return self.reply(404)
        if self.headers.get('Origin') not in ORIGINS:
            return self.reply(403)
        if self.headers.get_content_type() != 'application/json' or 'Transfer-Encoding' in self.headers:
            return self.reply(415)
        try:
            size = int(self.headers.get('Content-Length', '0'))
            if not 0 < size <= MAX_BYTES:
                return self.reply(413)
            body = self.rfile.read(size)
            require(len(body) == size)
            receipt = store(self.server.db_path, body)
        except (ValueError, TypeError, KeyError, RecursionError):
            return self.reply(400)
        except sqlite3.Error:
            return self.reply(503)
        self.reply(201, {'id': receipt})


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--db', type=Path, default=Path('hadm-feedback.sqlite3'))
    parser.add_argument('--port', type=int, default=8787)
    parser.add_argument('--import-files', type=Path, nargs='+')
    parser.add_argument('--list', action='store_true')
    args = parser.parse_args()
    if args.import_files:
        for path in args.import_files:
            with path.open('rb') as file:
                print(store(args.db, file.read(MAX_BYTES + 1)))
    elif args.list:
        if args.db.exists():
            with closing(sqlite3.connect(args.db)) as db:
                for row in db.execute('SELECT received, report FROM reports ORDER BY received DESC'):
                    print(*row)
    else:
        with ThreadingHTTPServer(('127.0.0.1', args.port), Inbox) as server:
            server.db_path = args.db
            server.serve_forever()
