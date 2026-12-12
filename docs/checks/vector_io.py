"""Compare vector_io binaries on macOS. Supply baseline, candidate, row count."""
from pathlib import Path
import hashlib,json,re,statistics,subprocess,sys,tempfile
bins=sys.argv[1:3]
n=int(sys.argv[3])
rows=[]
def run(i,op,path):
    r=subprocess.run(['/usr/bin/time','-l',bins[i],op,path,str(n)],capture_output=True,text=True)
    if r.returncode: raise RuntimeError(r.stderr)
    ns,check=r.stdout.strip().split()
    rss=int(re.search(r'(\d+)\s+maximum resident set size',r.stderr)[1])
    return dict(ns=int(ns),rss=rss,checksum=check)
for j in range(7):
    for i in [j%2,1-j%2]:
        with tempfile.TemporaryDirectory() as d:
            path=Path(d)/'store'
            w=run(i,'commit',path)
            r=run(i,'open',path)
            with next(path.glob('*.vec')).open('rb') as f:
                digest=hashlib.file_digest(f,'sha256').hexdigest()
            assert w['checksum']==r['checksum']
            if rows:
                assert w['checksum']==rows[0]['commit']['checksum']
                assert digest==rows[0]['sha256']
            rows.append(dict(round=j,version=i,commit=w,open=r,sha256=digest))
            print(j,i,w['rss'],r['rss'],flush=True)
            Path('vector-samples.json').write_text(json.dumps(dict(rows=n,dim=768,samples=rows),indent=2)+'\n')
for op in ('commit','open'):
    for i in range(2):
        print(op,i,[statistics.median(row[op][key] for row in rows if row['version']==i) for key in ('ns','rss')])
