import re,glob,json,statistics as st,io,contextlib,sys
src=open('./tab55.py',encoding='utf8').read()
buf=io.StringIO(); g={}
with contextlib.redirect_stdout(buf): exec(src,g)
S,n,b,w,wire=g['S'],g['n'],g['b'],g['w'],g['wire']
def hz(f):
    d={}
    for l in open(S+f,encoding='utf8',errors='replace'):
        m=re.match(r'\[(\w+) *\] (.+?) *\| DT +([\d.]+)ms +SQ +([\d.]+)ms .*?Peak +([\d.]+) vs +([\d.]+) MiB \| Disk +([\d.]+) vs +([\d.]+)',l)
        if m: d[m[2]]=tuple(map(float,m.groups()[2:]))
    return d
hn,hb,hw=hz('l55/res/harness_new.txt'),hz('l55/res/harness_b2.txt'),hz('w55/res/harness.txt')
with contextlib.redirect_stdout(io.StringIO()): wl,_=wire('l55/res/wire_*_*.txt'); ww,_=wire('w55/res/wire.txt')
def F(x): return '-' if x is None else f'{x:,.0f}' if abs(x)>=1000 else f'{x:.1f}' if abs(x)>=1 else f'{x:.2f}'
behind=[]
def C(ours,o,up,tag):
    "other value, bold when it is better than ours by more than 2 %"
    if o is None: return '-'
    if not ours or not o: return F(o)
    r=(o/ours if up else ours/o)
    if r>1.02: behind.append((tag,r,ours,o)); return f'**{F(o)}**'
    return F(o)
out=[]; P=out.append
def table(h,rows): P('| '+' | '.join(h)+' |'); P('|---|'+'---:|'*(len(h)-1)); [P('| '+' | '.join(r)+' |') for r in rows]; P('')
P('## Embedded, against SQLite and beta 2 (1M rows)\n'); rows=[]
for k in n:
    if k[0]=='table_after_writes': continue
    u=k[1]=='/s'; a,q=n[k]; x=w.get(k,(None,None)); t=k[0]+' '+k[1]
    rows.append([k[0],k[1],F(a),C(a,q,u,('SQLite, embedded, Linux',t)),C(a,b.get(k,(None,))[0],u,('beta 2, embedded, Linux',t)),F(x[0]),C(x[0],x[1],u,('SQLite, embedded, Windows',t))])
table(['Work','Unit','Linux: beta 3','SQLite','beta 2','Windows: beta 3','SQLite'],rows)
P('## Embedded, 32 scenarios (ms)\n'); rows=[]
for k in dict.fromkeys(list(hn)+list(hw)):
    a,q=hn.get(k,(None,)*6)[:2]; x=hw.get(k,(None,)*6); lim='LIMIT 10' in k
    rows.append([k,F(a),C(a,q,0,('SQLite, 32 scenarios, Linux',k)),'- (100 repeats only)' if lim else C(a,hb.get(k,(None,))[0],0,('beta 2, 32 scenarios, Linux',k)),F(x[0]) if x[0] else 'NOT RUN',C(x[0],x[1],0,('SQLite, 32 scenarios, Windows',k)),f'{hn[k][2]} / {hn[k][3]}' if k in hn else '-',f'{hn[k][4]} / {hn[k][5]}' if k in hn else '-'])
table(['Scenario','Linux: beta 3','SQLite','beta 2','Windows: beta 3','SQLite','RAM peak MiB, Linux (ours / SQLite)','Disk MiB, Linux (ours / SQLite)'],rows)
P('## PG Wire, against PostgreSQL 18 and beta 2\n'); rows=[]
for k in wl:
    if k in('rss_mb','disk_mb'): continue
    up=bool(re.search(r'_c\d+$',k)); v=wl[k]; x=ww.get('load' if k=='load_ms' else k,{}); t=k+(' /s' if up else ' ms')
    rows.append([k,'/s' if up else 'ms',F(v['new']),C(v['new'],v.get('pg'),up,('PostgreSQL, PG Wire, Linux',t)),C(v['new'],v.get('b2'),up,('beta 2, PG Wire, Linux',t)) if v.get('b2') and k!='load_ms' else '- (loaded another way)' if k=='load_ms' else 'error',F(x.get('dt')),C(x.get('dt'),x.get('pg'),up,('PostgreSQL, PG Wire, Windows',t)),C(x.get('dt'),x.get('pgdefault'),up,('PostgreSQL with open_datasync, Windows',t))])
ram=lambda v:[int(open(f).read().split()[-1]) for f in sorted(glob.glob(S+f'l55/res/ram_{v}_*.txt'))]
r={v:max(ram(v)) for v in('new','pg','b2')}; wr=dict(g['r'])
rows.append(['RAM peak','MiB',F(r['new']),F(r['pg']),F(r['b2']),F(wr['dt']),F(wr['pg']),'-']); rows.append(['Disk','MiB',F(wl['disk_mb']['new']),F(wl['disk_mb']['pg']),C(wl['disk_mb']['new'],wl['disk_mb']['b2'],0,('beta 2, PG Wire, Linux','disk')),F(ww['disk']['dt']),F(ww['disk']['pg']),'-'])
table(['Work','Unit','Linux: beta 3','PostgreSQL','beta 2','Windows: beta 3','PostgreSQL','PostgreSQL, its default sync'],rows)
def sc(v):
    q={}
    for f in glob.glob(S+f'l55/res/scen_{v}_*.json'):
        for x in json.load(open(f))['results']: q.setdefault(x['scenario'],[]).append((x['dt'].get('qps') or 0,x['pg18'].get('qps') or 0,x['dt_vs_pg_ratio']))
    return {k:[st.median(y[i] for y in x) for i in(0,1,2)]+[min(y[2] for y in x),max(y[2] for y in x)] for k,x in q.items()}
a,o=sc('new'),sc('b2'); rows=[]
for k in a:
    if a[k][2]<0.98: behind.append((('PostgreSQL, 15 scenarios, Linux',k),1/a[k][2],a[k][0],a[k][1]))
    rows.append([k,F(a[k][0]),F(a[k][1]),f'{a[k][2]:.2f}x',f'{a[k][3]:.2f}-{a[k][4]:.2f}',C(a[k][0],o[k][0],1,('beta 2, 15 scenarios, Linux',k))])
P('## PG Wire, 15 scenarios, Linux (per second)\n'); table(['Scenario','beta 3','PostgreSQL','beta 3 / PostgreSQL','Range over 3 rounds','beta 2'],rows)
if sys.argv[1]=='doc': print('\n'.join(out))
else:
    d={}
    for (t,k),rr,x,y in behind: d.setdefault(t,[]).append((rr,k,x,y))
    for t,l in d.items(): print(f'**{t}:** '+'; '.join(f'{k} {F(x)} / {F(y)}' for rr,k,x,y in sorted(l,reverse=True))+'.')
    q=[(k,*hn[k][2:]) for k in hn]; print('RAM higher than SQLite in',sum(x[1]>x[2] for x in q),'of',len(q),'; disk larger in',sum(x[3]>x[4] for x in q))
