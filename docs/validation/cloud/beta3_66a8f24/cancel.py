# Times a cross join and cancels it after 80 ms, with nothing but sockets
import socket,struct,threading,time,sys
port=int(sys.argv[1])
class C:
    def __init__(s):
        s.s=socket.create_connection(('127.0.0.1',port)); s.s.setsockopt(socket.IPPROTO_TCP,socket.TCP_NODELAY,1); s.b=b''
        p=struct.pack('!i',196608)+b'user\0postgres\0database\0dovetail\0\0'; s.s.sendall(struct.pack('!i',len(p)+4)+p); s.key=None; s.wait()
    def msg(s):
        while len(s.b)<5 or len(s.b)<1+struct.unpack('!i',s.b[1:5])[0]:
            d=s.s.recv(65536); assert d; s.b+=d
        n=1+struct.unpack('!i',s.b[1:5])[0]; t,m=s.b[:1],s.b[5:n]; s.b=s.b[n:]; return t,m
    def wait(s):
        code=None; row=None
        while True:
            t,m=s.msg()
            if t==b'K': s.key=m
            if t==b'E': code=[x[1:] for x in m.split(b'\0') if x[:1]==b'C'][0].decode()
            if t==b'D': row=m[6:].decode()
            if t==b'Z': return code or row
    def q(s,sql):
        p=sql.encode()+b'\0'; s.s.sendall(b'Q'+struct.pack('!i',len(p)+4)+p); return s.wait()
    def cancel(s):
        c=socket.create_connection(('127.0.0.1',port)); c.sendall(struct.pack('!ii',16,80877102)+s.key); c.recv(1); c.close()
c=C()
for n in 2500,20000:
    c.q('DROP TABLE IF EXISTS k'); c.q('CREATE TABLE k(id INT PRIMARY KEY)'); c.q(f'INSERT INTO k SELECT g FROM generate_series(1,{n}) g')
    sql='SELECT COUNT(*) FROM k a CROSS JOIN k b'; t=[]
    for _ in range(10 if n==2500 else 2): a=time.perf_counter(); r=c.q(sql); t.append(round((time.perf_counter()-a)*1000,1)); assert r==str(n*n),r
    out={}; late=[]
    for _ in range(40):
        at=[0]
        def go(): time.sleep(0.08); at[0]=time.perf_counter(); c.cancel()
        h=threading.Thread(target=go); h.start(); r=c.q(sql); e=time.perf_counter(); h.join(); time.sleep(0.02)
        k=r if r=='57014' else 'finished'; out[k]=out.get(k,0)+1
        if k=='57014': late.append((e-at[0])*1000)
        assert c.q('SELECT 1')=='1'
    print(n,'ms without cancel',sorted(t),'with cancel',out,'ms from cancel to answer at most',round(max(late),1) if late else None)
