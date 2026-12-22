# Kill a writer process mid group commit, then recover the SAME crash image with both versions.
import subprocess,time,shutil,os,sys,glob,re
n=int(sys.argv[1]); root='killpair'; shutil.rmtree(root,ignore_errors=True); os.mkdir(root); B={'3ae77a6':'vb','fixed':'head'}
bad={k:0 for k in B}; scan={k:0 for k in B}; byid={k:0 for k in B}; acked=0; done=0; t0=time.time()
for i in range(n):
    if time.time()-t0>100: break
    d=f'{root}/i{i}'; os.mkdir(d)
    p=subprocess.Popen(['./hs_fix.exe','--child-kill','mid_group_commit_kill',f'{d}/a.dtdb',f'{d}/acks'],stdout=subprocess.PIPE,stderr=subprocess.DEVNULL)
    assert b'READY' in p.stdout.readline(); time.sleep(0.08); alive=p.poll() is None; p.kill(); p.wait(); assert alive
    for k,v in B.items():
        c=f'{d}/{v}'; os.mkdir(c)
        for f in glob.glob(f'{d}/a.dtdb*'):
            if os.path.isfile(f) and not f.endswith('.lock'): shutil.copy(f,c)
        o=subprocess.run([f'./{v}/target/release/rec.exe',f'{c}/a.dtdb',f'{d}/acks'],capture_output=True,text=True); assert o.returncode==0,o.stderr
        m=re.search(r'acked=(\d+) rows=\d+ lost_in_scan=(\d+) lost_by_id=(\d+) integrity=(\w+)',o.stdout); s,b=int(m[2]),int(m[3])
        scan[k]+=s; byid[k]+=b
        if s or b or m[4]!='ok': bad[k]+=1; print(i,k,o.stdout.strip())
    acked+=int(m[1]); done+=1; shutil.rmtree(d)
print(f'crash_images={done} acked_rows={acked}')
for k in B: print(f'{k}: bad={bad[k]}/{done} lost_in_scan={scan[k]} lost_by_id={byid[k]}')
