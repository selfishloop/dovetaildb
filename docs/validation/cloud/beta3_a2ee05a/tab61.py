import re,glob,json,statistics as st
from collections import defaultdict
S='./'
def emb(pat):
    d=defaultdict(list); same=set()
    for f in glob.glob(S+pat):
        for l in open(f,encoding='utf8',errors='replace'):
            p=[x.strip() for x in l.split('|')]
            if len(p)>5 and re.match(r'^[\d.]+$',p[3]): d[p[1],p[2]].append((float(p[3]),float(p[4]))); same.add(p[5])
    return {k:(st.median(x[0] for x in v),st.median(x[1] for x in v)) for k,v in d.items()},same
n,s1=emb('l61/res/emb_new_*.txt'); b,_=emb('l61/res/emb_b2_*.txt'); w,s2=emb('w61/res/sqlite*.txt'); print(s1,s2)
print('EMB  key | lin new b2 sqlite | win new sqlite')
for k in n: print(*k,'|',n[k][0],b.get(k,('-',))[0],n[k][1],'|',*w.get(k,('-','-')))
def wire(files):
    d=defaultdict(lambda:defaultdict(list)); h=defaultdict(set)
    for f in sorted(glob.glob(S+files)):
        for l in open(f,encoding='utf8',errors='replace'):
            p=l.split()
            if len(p)>2 and p[0] in('dt','pg','pgdefault','new','b2') and re.match(r'^[\d.]+$',p[2]):
                d[p[1]][p[0]].append(float(p[2]))
                if len(p)==4 and len(p[3])==8: h[p[1]].add(p[3])
            elif 'ERROR' in l or 'FAIL' in l or l.startswith('# ') and 'round' not in l and 'sync' not in l: print('!',f[-14:],l.strip()[:200])
            elif 'mb' in l or 'disk' in l: print('  ',l.strip())
    return {k:{e:st.median(x) for e,x in v.items()} for k,v in d.items()},{k:len(v) for k,v in h.items() if len(v)>1}
for q,f in (('LINUX','l61/res/wire_*_*.txt'),('WINDOWS','w61/res/wire.txt')):
    d,h=wire(f); print('WIRE',q,'different answers:',h)
    for k,v in d.items(): print(k,v)
for f in sorted(glob.glob(S+'l61/res/ram_*.txt')): print(f[-12:],open(f).read().split()[-1:])
r=defaultdict(int)
for l in open(S+'w61/res/ram.txt',encoding='utf8',errors='replace'): p=l.split(); r[p[0]]=max(r[p[0]],int(p[1]))
print('win ram',dict(r))
for v in('new','b2'):
    q=defaultdict(list)
    for f in glob.glob(S+f'l61/res/scen_{v}_*.json'):
        for x in json.load(open(f))['results']: q[x['scenario']].append((x['dt'].get('qps') or 0,x['pg18'].get('qps') or 0,x['dt_vs_pg_ratio']))
    print('SCEN',v); [print(' ',k,round(st.median(y[2] for y in x),2),round(st.median(y[0] for y in x),1),round(st.median(y[1] for y in x),1)) for k,x in q.items()]
