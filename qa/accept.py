"""Black-box Windows release acceptance. Only synthetic writes under a single temp root."""
from pathlib import Path
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import ctypes
from ctypes import wintypes as wt
import hashlib, json, os, re, subprocess, sys, tempfile, time
sys.stdout.reconfigure(encoding='utf-8')
binary=Path(sys.argv[1]).resolve(strict=True)
if os.name!='nt': raise SystemExit('Windows required')
report={'sha256':hashlib.sha256(binary.read_bytes()).hexdigest(),'size':binary.stat().st_size,'checks':[]}
def ok(statement):
    report['checks'].append(statement)
def cmd_request(i, op, args):
    return {'jsonrpc':'2.0','id':i,'method':'tools/call','params':{'name':op,'arguments':args}}
class Client:
    def __init__(self,cwd,*flags):
        self.p=subprocess.Popen([str(binary),*flags],cwd=cwd,stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,stderr=subprocess.PIPE,creationflags=subprocess.CREATE_NO_WINDOW)
        self.i=0
    def send(self,msg):
        self.p.stdin.write(json.dumps(msg,ensure_ascii=False,separators=(',',':')).encode()+b'\n')
        self.p.stdin.flush()
    def receive(self):
        b=self.p.stdout.readline()
        assert b,'unexpected disconnect'
        return json.loads(b)
    def start(self):
        pref='io.modelcontextprotocol/'
        self.send(dict(jsonrpc='2.0',id='q',method='server/discover',params={'_meta':{
            pref+'protocolVersion':'2026-07-28',pref+'clientCapabilities':{},pref+'clientInfo':{'name':'acceptance','version':'1'}}}))
        msg=self.receive()
        assert msg['result']['supportedVersions']==['2026-07-28']
        return msg['result']
    def run(self,op,a,reject=False):
        self.i+=1
        self.send(cmd_request(self.i,op,a))
        reply=self.receive()
        assert reply['id']==self.i
        if 'error' in reply:
            assert reject,reply['error']
            return reply['error']['message']
        r=reply['result']
        assert bool(r.get('isError'))==reject,(op, str(r)[:220])
        text=r['content'][0]['text']
        assert len(text.encode('utf-8'))<=11_776, (op,'oversized response')
        assert 'message shortened' not in text, (op,'unexpected fallback')
        return text
    def shutdown(self):
        if not self.p.stdin.closed: self.p.stdin.close()
        if self.p.wait(timeout=5)!=0:raise RuntimeError('server failed')
        assert not self.p.stderr.read(1024)
        self.p.stdout.close()
        self.p.stderr.close()
@contextmanager
def peer(cwd,*flags):
    c=Client(cwd,*flags)
    try:yield c
    finally:c.shutdown()
def rev(s):
    return re.search(r'rev=([a-f0-9]{16})',s).group(1)
def digest(s):return hashlib.sha256(s).hexdigest()[:16]
def attrs(f):return f.stat().st_file_attributes
def new_stdout(root):
    out=subprocess.run([str(binary),'--version'],cwd=root,input=b'',capture_output=True,timeout=3,check=True)
    assert out.stdout.startswith(b'codex-files ') and not out.stderr
    report['version']=out.stdout.decode().strip()
def scenario(base):
    project=base/'课程 策略 [校区二]'; docs=base/'参考 手册'; other=base/'其他项目'
    for f in (project,docs,other):f.mkdir()
    b=project/'-排课规则.ini'
    initial=b'\xef\xbb\xbf'+'门店=上海\r\n最晚取消=15\r\n结算=系统'.encode()
    b.write_bytes(initial)
    (other/b.name).write_bytes(b'sibling')
    (docs/'手册.md').write_bytes('价格规则\r\n按门店执行'.encode('gbk'))
    (project/'@guide').mkdir()
    (project/'@guide'/'手册.md').write_bytes(b'local file')
    new_stdout(project)
    flags=['--read-root','guide='+str(docs)]
    with peer(project,*flags) as c:
        desc=c.start()['instructions']
        assert '@guide/' in desc and str(docs) not in desc
        paths=[{'path':'@guide/手册.md','encoding':'gbk'},{'path':b.name,'start':2,'end':2},'./@guide/手册.md']
        v=c.run('read',dict(files=paths))
        assert '价格规则\n按门店执行' in v and '最晚取消=15' in v and '门店=上海' not in v and 'local file' in v
        assert digest(initial) in v
        before=set(project.iterdir())
        for path in ['@guide/手册.md',str(docs/'手册.md'),b.name+':stream','NUL.txt','\\\\.\\NUL','C:temp.txt']:
            c.run('write',dict(path=path,text='X'),True)
        assert set(project.iterdir())==before
        assert (other/b.name).read_bytes()==b'sibling' and (docs/'手册.md').read_bytes()=='价格规则\r\n按门店执行'.encode('gbk')
        sibling=other/b.name
        relative='../其他项目/'+b.name
        for path in (str(sibling),relative):
            assert 'sibling' in c.run('read',dict(files=[path]))
        for op,args in (
            ('find',dict(path=str(other),pattern='./*.INI')),
            ('grep',dict(path='../其他项目',pattern='sibling',mode='files')),
        ):
            result=c.run(op,args).strip()
            assert Path(result)==sibling and 'sibling' in c.run('read',dict(files=[result])),result
        c.run('write',dict(path='../其他项目/new.txt',text='new sibling'))
        sibling_rev=rev(c.run('read',dict(files=[str(other/'new.txt')])))
        c.run('edit',dict(path=str(other/'new.txt'),old='new sibling',new='updated sibling',rev=sibling_rev))
        assert (other/'new.txt').read_bytes()==b'updated sibling'
        assert sibling.read_bytes()==b'sibling' and b.read_bytes()==initial
        ok('cross-project absolute and relative read, search, create and edit; original untouched')
        ok('aliased GBK and explicit read-root write protection')
        both=c.run('read',dict(files=['missing.txt',b.name]),True)
        assert '最晚取消=15' in both and 'missing.txt' in both
        patch=dict(path=b.name,old='最晚取消=15',new='最晚取消=25',rev=digest(initial))
        dry=c.run('edit',dict(**patch,dry_run=True))
        assert b.read_bytes()==initial and 'proposed' in dry
        changed=c.run('edit',patch)
        expected=initial.replace(b'=15',b'=25')
        assert b.read_bytes()==expected and rev(changed)==digest(expected)
        assert attrs(b)&0x100==0
        c.run('write',dict(path=b.name,text='old',rev=patch['rev']),True)
        c.run('write',dict(path=b.name,text='old'),True)
        assert b.read_bytes()==expected and set(project.iterdir())==before
        assert '25' in c.run('grep',dict(pattern='^最晚取消=25$',glob='*.ini',mode='lines'))
        ok('dry run, actual BOM/line endings/file attributes, stale and blind overwrite refusal')
        for i,(text,old) in enumerate([('a\rb\na\nb','a\nb'),('aaaa','aa'),('中文中中文中','中文中')]):
            f=project/f'conflict{i}.txt'
            f.write_bytes(text.encode())
            c.run('edit',dict(path=f.name,old=old,new='NO',rev=digest(f.read_bytes())),True)
            assert f.read_bytes()==text.encode()
        ok('mixed newline, repeated and overlapping targets rejected')
        c.run('write',dict(path='append.txt',text='设计\n'),False)
        assert (project/'append.txt').read_bytes()=='设计\n'.encode()
        report['new_attributes']=hex(attrs(project/'append.txt'))
        c.run('write',dict(path='wrong.txt',text='错误编码',encoding='gbk'),True)
        assert not (project/'wrong.txt').exists()
        ok('new UTF-8 file, exact bytes, invalid requested encoding refused')
        f=project/'日志.utf16'
        content=('🙂汉字🙂x'*921+'\r\n')*2+'结束\r原文'
        raw=b'\xfe\xff'+content.encode('utf-16-be')
        f.write_bytes(raw)
        item={'path':f.name,'start':1,'end':3}
        bodies=[]
        for _ in range(64):
            h,body=c.run('read',dict(files=[item],budget=513)).split('\n',1)
            assert rev(h)==digest(raw) and len(body)<=513
            bodies.append(body)
            if ' complete' in h:break
            nxt=json.loads(h.split(' next=',1)[1])
            assert item!=nxt and nxt['end']==3
            item=nxt
        assert ''.join(bodies)==content.replace('\r\n','\n').replace('\r','\n').rsplit('\n',1)[0]+'\n'
        c.run('edit',dict(path=f.name,old='结束',new='归档',rev=digest(raw)))
        assert f.read_bytes()==b'\xfe\xff'+content.replace('结束','归档').encode('utf-16-be')
        ok(f'UTF-16BE + emoji + mixed newlines, {len(bodies)} bounded pages reconstructed')
        t=project/'overlap.md'
        t.write_bytes(('x'*8191+'\r\n甲\r乙\r\n丙\n乙\r戊').encode())
        got=c.run('grep',dict(path=t.name,pattern='^乙$',context=1,limit=2,mode='lines'))
        pages=[]
        while True:
            pages.append(got.partition('\n[next offset=')[0])
            nxt=re.search(r'\[next offset=(\d+)\]',got)
            if not nxt:break
            assert len(pages)<16
            got=c.run('grep',dict(path=t.name,pattern='^乙$',context=1,limit=2,offset=int(nxt.group(1)),mode='lines'))
        unpaged=c.run('grep',dict(path=t.name,pattern='^乙$',context=1,mode='lines'))
        assert '\n'.join(pages)==unpaged and ':3:' in unpaged and ':5:' in unpaged and unpaged.count('丙')==1,unpaged[:200]
        ok('grep across an 8 KiB boundary, CR and CRLF align, overlap context and pagination')
        grouped=project/'grouped.txt'
        grouped.write_text('a\nhit\nb\nhit\nc\n',encoding='utf-8')
        args=dict(path=grouped.name,pattern='hit',context=1)
        full=c.run('grep',dict(args,mode='lines'))
        restored=[]
        offset=0
        while True:
            got=c.run('grep',dict(args,limit=2,offset=offset))
            rows=got.splitlines()
            assert rows[0].startswith('grouped.txt:'),got
            nxt=re.fullmatch(r'\[next offset=(\d+)\]',rows[-1])
            if nxt: rows.pop()
            restored.extend('grouped.txt:'+row[2:] if row.startswith('  ') else row for row in rows)
            if not nxt: break
            offset=int(nxt.group(1))
            assert offset < 10
        assert '\n'.join(restored)==full,(restored,full)
        ok('grouped grep restores full lines across page boundaries')
        giant=project/'单行数据.txt'
        giant.write_bytes(('数'*399999+'MUST_FIND'+'数'*852).encode())
        got=c.run('grep',dict(path=giant.name,pattern='MUST_FIND'))
        assert 'MUST_FIND' in got and ':400000:' in got and len(got)<1200
        ok('late match in long line, visible content and Unicode column')
        # A single long line must neither crowd out the batch nor stall the cursor.
        encoded=other/'长行.txt'
        data=('Tg70aq9Ji0Pz' * 900)+'💡中文'
        encoded.write_bytes(data.encode())
        request=str(encoded)
        chunks=[]
        for _ in range(6):
            head,body=c.run('read',dict(files=[request])).split('\n',1)
            assert 0<len(body.encode())<=4096
            chunks.append(body)
            if ' complete' in head:break
            nxt=json.loads(head.split(' next=',1)[1])
            assert nxt!=request and nxt['column']==1+sum(map(len,chunks))
            request=nxt
        assert ''.join(chunks)==data
        # A batch is limited by its reply, not by an arbitrary file count.
        small=project/'批读.txt'
        small.write_text('甲\n乙\n',encoding='utf-8')
        for count in (40,80):
            batch=[dict(path=small.name,start=1+i%2,end=1+i%2) for i in range(count)]
            got=c.run('read',dict(files=batch,numbers=True))
            assert got.count('1\t甲\n')==count//2 and got.count('2\t乙\n')==count//2
        indexed=other/'索引.txt'
        indexed.write_text('甲',encoding='utf-8')
        got=c.run('read',dict(files=[str(indexed)]*160))
        assert got.startswith('#N refers') and got.count('甲')==160 and got.count('rev=')==160
        # An explicit larger budget can read more of a single long line.
        got=c.run('read',dict(files=[str(encoded)],budget=7000))
        head,body=got.split('\n',1)
        assert len(body)==7000 and 'next=' in head
        chinese=project/'中文长行.txt'
        chinese.write_text('甲'*3000,encoding='utf-8')
        got=c.run('read',dict(files=[chinese.name],budget=2500))
        assert got.split('\n',1)[1]=='甲'*2500
        too_many=c.run('read',dict(files=['missing']*2500),True)
        assert 'split' in too_many and 'internal' not in too_many
        ok('40 and 80 ordered ranges, explicit long-line budget, oversized batch guidance')
        large=other/'批次.log'
        with large.open('wb') as out:
            out.write('第一行\r\n'.encode())
            for _ in range(257):out.write(b'x'*65535+b'\n')
            out.write('末行\r\n'.encode())
        text=c.run('read',dict(files=[dict(path=str(large),start=n,end=n) for n in (1,259)]))
        assert text.count('readonly')==2 and 'rev=' not in text
        assert '第一行' in text and '末行' in text
        assert '末行' in c.run('grep',dict(path=str(large),pattern='末行',encoding='utf-8'))
        errors=c.run('read',dict(files=['缺'*460+str(i) for i in range(32)]),True)
        assert errors.count('ERROR')==32
        ok('bounded batch errors, lossless long-line continuation, large UTF-8 range reads and grep')
        with peer(project,'--read-only') as ro:
            ro.start()
            ro.run('write',dict(path='refused.txt',text='z'),True)
            assert not (project/'refused.txt').exists()
            assert '最晚取消=25' in ro.run('read',dict(files=[b.name]))
        with peer(project,*flags) as d:
            d.start()
            tasks=[dict(path=b.name,rev=digest(expected),old='25',new=str(n)) for n in (40,50)]
            def attempt(pair):
                client,req=pair
                client.i+=1
                client.send(cmd_request(client.i,'edit',req))
                return client.receive()['result']
            with ThreadPoolExecutor(2) as pool:
                out=list(pool.map(attempt,zip([c,d],tasks)))
            assert sum(bool(r.get('isError')) for r in out)==1,out
            assert b.read_bytes() in [expected.replace(b'=25',v) for v in (b'=40',b'=50')]
            assert not list(project.glob('.filetools-recovery-*'))
        ok('read-only service and two independent processes racing on one revision')
        try:
            os.link(b,project/'hard.ini')
        except OSError as e:
            report['hardlink']='unverified '+repr(e)
        else:
            raw=b.read_bytes()
            c.run('edit',dict(path='hard.ini',old='系统',new='本地',rev=digest(raw)),True)
            assert raw==b.read_bytes()
            ok('hard-linked file write refused, original unchanged')
        assert not [p for p in project.iterdir() if p.name.startswith('.tmp')]
    return project

def read_hook_accept(root):
    files=[root/'hook-a.md',root/'hook-b.txt']
    for f in files:f.write_text('SYNTHETIC_HOOK_BODY',encoding='utf-8')
    command="Get-Content -Raw 'hook-a.md'"
    args=dict(command=command,cwd=str(root))
    with peer(root) as c:
        c.start()
        c.run('read_hook',args,True)
    with peer(root,'--read-hook') as c:
        c.start()
        for cmd in (command, command+"; Get-Content -Raw -LiteralPath \"hook-b.txt\""):
            text=c.run('read_hook',dict(command=cmd,cwd=str(root)))
            result=json.loads(text)['hookSpecificOutput']
            assert result['hookEventName']=='PreToolUse' and result['permissionDecision']=='deny',result
            assert 'tools.mcp__files__read' in result['permissionDecisionReason'],result
            assert cmd not in text and 'SYNTHETIC_HOOK_BODY' not in text
        for cmd,cwd in ((command+' | Select-String x',root),
                        (command+"; Write-Output 'x'",root),
                        (command,root.parent/'其他项目')):
            assert json.loads(c.run('read_hook',dict(command=cmd,cwd=str(cwd))))=={}
    assert all(f.read_text(encoding='utf-8')=='SYNTHETIC_HOOK_BODY' for f in files)
    ok('opt-in read hook denies literal document reads and leaves other commands untouched')

@contextmanager
def test_mutex(path):
    k=ctypes.WinDLL('kernel32',use_last_error=True)
    k.CreateMutexW.argtypes=wt.LPVOID,wt.BOOL,wt.LPCWSTR
    k.CreateMutexW.restype=wt.HANDLE
    k.ReleaseMutex.argtypes=(wt.HANDLE,)
    k.CloseHandle.argtypes=(wt.HANDLE,)
    name='Global\\FileTools-'+hashlib.sha256(str(path.resolve()).lower().encode()).hexdigest()
    h=k.CreateMutexW(None,True,name)
    assert h and ctypes.get_last_error()!=183
    try: yield
    finally:
        assert k.ReleaseMutex(h)
        assert k.CloseHandle(h)
def lifecycle(root):
    f=root/'gated.ini'
    f.write_bytes(b'version=1')
    edit=dict(path=f.name,old='version=1',new='version=2',rev=digest(f.read_bytes()))
    # The test controls the same lock as the tool. Verify it is a real barrier first.
    with peer(root) as c:
        c.start()
        with test_mutex(f):
            c.send(cmd_request('ready','edit',edit))
            with ThreadPoolExecutor(1) as pool:
                future=pool.submit(c.receive)
                time.sleep(.2)
                assert not future.done() and f.read_bytes()==b'version=1'
                c.send({'jsonrpc':'2.0','method':'notifications/cancelled','params':{'requestId':'ready'}})
                c.send(dict(jsonrpc='2.0',method='ping',id='after_cancel'))
                m=future.result(timeout=4)
                assert m['id']=='after_cancel',m
        assert f.read_bytes()==b'version=1'
        ok('cancelled in-flight edit released lock, same connection remains usable')
    with test_mutex(f):
        d=Client(root)
        d.start()
        d.send(cmd_request(800,'edit',edit))
        for i in range(15):d.send(cmd_request(801+i,'write',dict(path='not-created-%d'%i,text='stop')))
        time.sleep(.15)
        assert not list(root.glob('not-created-*'))
        start=time.perf_counter()
        d.shutdown()
        report['pending_exit_ms']=round((time.perf_counter()-start)*1000,1)
        assert report['pending_exit_ms']<2500
    assert f.read_bytes()==b'version=1' and not list(root.glob('not-created-*'))
    ok('EOF with 1 active and 15 queued writes, no modification')
    with peer(root) as c:
        c.start()
        # Each request has its own id. Realistic clients read while they write.
        def get_all():
            return [c.receive() for _ in range(320)]
        with ThreadPoolExecutor(1) as p:
            result=p.submit(get_all)
            for i in range(320):
                c.send(cmd_request(i,'read',dict(files=['gated.ini'])))
            answers=result.result(timeout=12)
            assert len({m['id'] for m in answers})==320
            rejected=[m for m in answers if 'error' in m]
            assert all(m['error']['code']==-32000 for m in rejected)
            assert all('version=1' in str(m['result']) for m in answers if 'result' in m)
            report['burst']={'requested':320,'overload_replies':len(rejected),'completed':len(answers)-len(rejected)}
            assert not rejected, 'small read queue could not absorb the 320-request burst'
        assert 'version=1' in c.run('read',dict(files=['gated.ini']))
        ok('320 messages, every id accounted for and service still usable')
def main():
    with tempfile.TemporaryDirectory(prefix='files-accept-') as d:
        root=scenario(Path(d))
        read_hook_accept(root)
        lifecycle(root)
    assert not Path(d).exists()
    report['cleaned']=True
    assert not int(report['new_attributes'],16) & 0x100, 'new user file retains FILE_ATTRIBUTE_TEMPORARY'
if __name__=='__main__':
    try:main()
    finally:print(json.dumps(report,ensure_ascii=False,indent=2))
