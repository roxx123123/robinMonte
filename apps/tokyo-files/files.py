import sqlite3, json
from contextlib import closing
import os, stat, html, secrets, shutil, tempfile, threading, socketserver, time, re
from pathlib import Path
from urllib.parse import quote,unquote
from http.server import BaseHTTPRequestHandler
from datetime import datetime,timezone,timedelta
base=Path('/var/lib/tokyo-files')
inbox=base/'received'
database=base/'notes.sqlite3'

def init_notes():
    with closing(sqlite3.connect(database)) as db, db:
        db.execute('CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, nonce TEXT UNIQUE NOT NULL, created INTEGER NOT NULL, body TEXT NOT NULL)')

def note_record(row):
    stamp=datetime.fromtimestamp(row[1], timezone(timedelta(hours=8)))
    return dict(id=row[0], created=stamp.strftime('%Y-%m-%d %H:%M:%S'), body=row[2])

outbox=Path('/srv/tokyo-files/sent')
origin=os.environ['PUBLIC_ORIGIN']
owner=os.environ['MONTE_FILE_OWNER']
limit=512*1024**2
lock=threading.Lock()
def safe(n):
    return n and not n.startswith('.') and len(n.encode())<=240 and not re.search(r'[/\\\x00-\x1f\x7f\u202a-\u202e\u2066-\u2069]',n)
def rows(folder):
    data=[]
    for p in folder.iterdir():
        s=p.lstat()
        if not safe(p.name) or not stat.S_ISREG(s.st_mode):continue
        t=datetime.fromtimestamp(s.st_mtime,timezone(timedelta(hours=8))).strftime('%Y-%m-%d %H:%M')
        url='/tokyo/'+('sent/' if folder==outbox else 'received/')+quote(p.name)
        data.append((s.st_mtime,f'<li><div><strong>{html.escape(p.name)}</strong><small>{t}　·　{s.st_size/1024:,.1f} KB</small></div><a download href="{url}">下载</a></li>'))
    return ''.join(d for _,d in sorted(data,reverse=True)) or '<p>暂无文件</p>'
class Handler(BaseHTTPRequestHandler):
    def log_message(self,*args):pass
    def setup(self):
        super().setup()
        self.connection.settimeout(90)
    def reply(self,status,body='',typ='text/plain; charset=utf-8',name=None):
        data=body.encode() if isinstance(body,str) else body
        self.send_response(status)
        self.send_header('Content-Type',typ)
        self.send_header('Cache-Control','private, no-store')
        self.send_header('X-Content-Type-Options','nosniff')
        self.send_header('Referrer-Policy','no-referrer')
        self.send_header('Content-Security-Policy',"default-src 'none'; style-src 'unsafe-inline'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'" if not name else "sandbox; default-src 'none'")
        if name:self.send_header('Content-Disposition',"attachment; filename*=UTF-8''"+quote(name))
        self.send_header('Content-Length',str(os.fstat(data.fileno()).st_size if name else len(data)))
        self.end_headers()
        if self.command!='HEAD':
            if name:shutil.copyfileobj(data,self.wfile,262144)
            else:self.wfile.write(data)
    def allowed(self):
        return self.headers.get_all('X-Verified-Owner')==[owner]
    def list_notes(self, before):
        with closing(sqlite3.connect(database)) as db:
            rows=db.execute('SELECT id,created,body FROM notes WHERE id < ? ORDER BY id DESC LIMIT 11',(before,)).fetchall()
        payload=dict(notes=[note_record(r) for r in rows[:10]],more=len(rows)>10)
        self.reply(200,json.dumps(payload,ensure_ascii=False),'application/json; charset=utf-8')

    def save_note(self):
        nonce=self.headers.get('X-Note-ID','')
        if self.headers.get_content_type()!='text/plain' or not re.fullmatch('[0-9a-f]{32}',nonce):
            return self.reply(400,'请求无效，请刷新页面')
        size=self.headers.get('Content-Length','')
        if not re.fullmatch('[0-9]{1,10}',size) or self.headers.get('Transfer-Encoding'):
            return self.reply(411,'缺少文字长度')
        if int(size)>80000:return self.reply(413,'文字超出长度限制')
        raw=self.rfile.read(int(size))
        if len(raw)!=int(size):return self.reply(400,'文字接收不完整')
        try:body=raw.decode('utf-8')
        except UnicodeDecodeError:return self.reply(400,'请使用 UTF-8 文字')
        if not body.strip() or chr(0) in body:return self.reply(400,'请输入有效文字')
        if len(body)>20000:return self.reply(413,'单条最多 20,000 字符')
        if shutil.disk_usage(base).free<10*1024**3:return self.reply(507,'存储空间不足')
        try:
            with closing(sqlite3.connect(database)) as db, db:
                db.execute('INSERT INTO notes(nonce,created,body) VALUES (?,?,?) ON CONFLICT(nonce) DO NOTHING',(nonce,int(time.time()),body))
                row=db.execute('SELECT id,created,body FROM notes WHERE nonce=?',(nonce,)).fetchone()
        except sqlite3.Error:return self.reply(503,'暂时无法写入，请重试')
        if row[2]!=body:return self.reply(409,'记录编号重复，请重试')
        self.reply(201,json.dumps(note_record(row),ensure_ascii=False),'application/json; charset=utf-8')

    def do_GET(self):
        if not self.allowed():return self.reply(403)
        note_page=re.fullmatch(r'/tokyo/notes(?:\?before=([0-9]{1,18}))?',self.path)
        if note_page:return self.list_notes(int(note_page[1]) if note_page[1] else 2**63-1)
        path=self.path.partition('?')[0]
        if path in ('/tokyo/','/tokyo'):
            return self.reply(200,Path('index.html').read_text().replace('<!--SENT-->',rows(outbox)).replace('<!--IN-->',rows(inbox)),'text/html; charset=utf-8')
        if path=='/tokyo/upload.js':return self.reply(200,Path('upload.js').read_bytes(),'text/javascript')
        if path=='/tokyo/plan.html':return self.reply(200,Path('plan.html').read_bytes(),'text/html; charset=utf-8')
        for folder,prefix in [(inbox,'/tokyo/received/'),(outbox,'/tokyo/sent/')]:
            if not path.startswith(prefix):continue
            n=unquote(path[len(prefix):])
            if not safe(n):break
            try:
                with os.fdopen(os.open(folder/n,os.O_RDONLY|os.O_NOFOLLOW|os.O_NONBLOCK),'rb') as f:
                    if stat.S_ISREG(os.fstat(f.fileno()).st_mode):return self.reply(200,f,'application/octet-stream',n)
            except OSError:break
        return self.reply(404)
    do_HEAD=do_GET
    def do_POST(self):
        if not self.allowed() or self.headers.get_all('Origin')!=[origin] or self.headers.get('Sec-Fetch-Site','same-origin')!='same-origin':return self.reply(403)
        if self.path=='/tokyo/notes':return self.save_note()
        if self.path!='/tokyo/upload' or self.headers.get('Content-Type')!='application/octet-stream':return self.reply(403)
        n=unquote(self.headers.get('X-Upload-Name','')).strip()
        if not safe(n) or len(n.encode())>220:return self.reply(400,'请使用不含路径的普通文件名')
        size=self.headers.get('Content-Length','')
        if not re.fullmatch('[0-9]{1,12}',size) or self.headers.get('Transfer-Encoding'):return self.reply(411,'需要明确文件大小')
        size=int(size)
        if size>limit:return self.reply(413,'单个文件限 512 MiB')
        if not lock.acquire(False):return self.reply(409,'已有上传进行中，请稍后重试')
        tmp=None
        try:
            if shutil.disk_usage(inbox).free-size<10*1024**3 or sum(p.stat().st_size for p in inbox.iterdir())+size>5*1024**3:return self.reply(507,'存储空间不足')
            with tempfile.NamedTemporaryFile(dir=inbox,prefix='.part-',delete=False) as f:
                tmp=f.name
                left=size
                while left:
                    buf=self.rfile.read(min(left,262144))
                    if not buf:return self.reply(400,'上传不完整')
                    f.write(buf)
                    left-=len(buf)
                f.flush()
                os.fsync(f.fileno())
            try:os.link(tmp,inbox/n)
            except FileExistsError:
                p=Path(n)
                n=p.stem+'-'+secrets.token_hex(4)+p.suffix
                os.link(tmp,inbox/n)
            self.reply(201,n)
        finally:
            if tmp:Path(tmp).unlink(missing_ok=True)
            lock.release()
class Service(socketserver.ThreadingMixIn,socketserver.UnixStreamServer):
    daemon_threads=True
if __name__=='__main__':
    import socket
    init_notes()
    inbox.mkdir(mode=0o700,exist_ok=True)
    for p in inbox.glob('.part-*'):p.unlink()
    with Service('',Handler,bind_and_activate=False) as server:
        server.socket.close()
        server.socket=socket.socket(fileno=3)
        server.serve_forever()
