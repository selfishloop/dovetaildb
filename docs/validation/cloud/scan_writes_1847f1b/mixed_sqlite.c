// The same readers-next-to-writers test as mixed.rs, on SQLite (WAL, synchronous=NORMAL). args: dir text|prep. ops/s.
// text: SQL is parsed for every statement, as mixed.rs does for reads and transactions. prep: prepared once.
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
typedef struct sqlite3 DB; typedef struct sqlite3_stmt ST;
int sqlite3_open_v2(const char*,DB**,int,const char*); int sqlite3_close(DB*); int sqlite3_busy_timeout(DB*,int);
int sqlite3_exec(DB*,const char*,int(*)(void*,int,char**,char**),void*,char**); const char*sqlite3_errmsg(DB*);
int sqlite3_prepare_v2(DB*,const char*,int,ST**,const char**); int sqlite3_step(ST*); int sqlite3_reset(ST*); int sqlite3_finalize(ST*);
int sqlite3_bind_int64(ST*,int,long long); long long sqlite3_column_int64(ST*,int); const char*sqlite3_libversion(void);
static char path[512]; static int prep, txn; static const char*name; static atomic_int stop; static atomic_llong sink, errs;
static DB*conn(void){DB*d; if(sqlite3_open_v2(path,&d,2|4|0x8000,0)){puts("open failed");exit(1);} sqlite3_busy_timeout(d,10000);
 sqlite3_exec(d,"PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-16384;",0,0,0); return d;}
static void ex(DB*d,const char*q){char*e=0; if(sqlite3_exec(d,q,0,0,&e)){atomic_fetch_add(&errs,1);}}
static long long run(DB*d,ST**s,const char*q,long long a,long long b,int n){
 if(!*s && sqlite3_prepare_v2(d,q,-1,s,0)){atomic_fetch_add(&errs,1);return 0;}
 if(n>0)sqlite3_bind_int64(*s,1,a); if(n>1)sqlite3_bind_int64(*s,2,b); long long x=0; int r; while((r=sqlite3_step(*s))==100)x+=sqlite3_column_int64(*s,0);
 if(r!=101)atomic_fetch_add(&errs,1); if(prep)sqlite3_reset(*s); else{sqlite3_finalize(*s);*s=0;} return x;}
static void*writer(void*a){long w=(long)a; DB*d=conn(); ST*s=0; long long n=0; char q[128]; while(!stop){long long id=(n*7%10000)*2+w;
 if(txn)ex(d,"BEGIN IMMEDIATE");
 if(prep)run(d,&s,"UPDATE t SET n=?1 WHERE id=?2",n,id,2); else{snprintf(q,128,"UPDATE t SET n = %lld WHERE id = %lld",n,id);run(d,&s,q,0,0,0);}
 if(txn)ex(d,"COMMIT"); n++;} sqlite3_finalize(s); sqlite3_close(d); return(void*)n;}
static void*reader(void*a){long long b=(long)a*13,n=b,x=0; DB*d=conn(); ST*s=0; char q[128]; while(!stop){
 if(*name=='s')x+=run(d,&s,"SELECT COUNT(*), SUM(g) FROM t WHERE n >= 0",0,0,0);
 else{int ix=*name=='i'; long long k=ix?n%2000:n*7%20000; const char*c=ix?"g":"id"; if(prep)snprintf(q,128,"SELECT id FROM t WHERE %s = ?1",c); else snprintf(q,128,"SELECT id FROM t WHERE %s = %lld",c,k); x+=run(d,&s,q,k,0,prep);} n++;}
 atomic_fetch_add(&sink,x); sqlite3_finalize(s); sqlite3_close(d); return(void*)(n-b);}
int main(int c,char**v){prep=!strcmp(v[2],"prep"); char q[600]; snprintf(q,600,"rm -rf %s; mkdir -p %s",v[1],v[1]); if(system(q))return 1; snprintf(path,512,"%s/a.db",v[1]);
 DB*d=conn(); ex(d,"CREATE TABLE t (id INTEGER PRIMARY KEY, g BIGINT, n BIGINT); BEGIN"); for(int i=0;i<20000;i++){snprintf(q,600,"INSERT INTO t VALUES (%d,%d,0)",i,i%2000);ex(d,q);} ex(d,"COMMIT; CREATE INDEX ib ON t (g)");
 struct{const char*n;int r,w,t;}cs[]={{"scan",2,0,0},{"scan",2,2,0},{"scan",2,2,1},{"index",4,0,0},{"index",2,2,0},{"index",2,2,1},{"point",2,2,0},{"point",2,2,1},{"write",0,2,0},{"write",0,2,1}};
 for(int i=0;i<10;i++){name=cs[i].n;txn=cs[i].t;stop=0;pthread_t R[4],W[2];struct timespec a,b;clock_gettime(1,&a);
  for(long j=0;j<cs[i].w;j++)pthread_create(&W[j],0,writer,(void*)j); for(long j=0;j<cs[i].r;j++)pthread_create(&R[j],0,reader,(void*)j);
  usleep(700000);stop=1;long long r=0,w=0;void*x;for(int j=0;j<cs[i].r;j++){pthread_join(R[j],&x);r+=(long long)x;}for(int j=0;j<cs[i].w;j++){pthread_join(W[j],&x);w+=(long long)x;}
  clock_gettime(1,&b);double e=b.tv_sec-a.tv_sec+(b.tv_nsec-a.tv_nsec)/1e9;const char*t=txn?"_txn":"";
  if(cs[i].r)printf("%s_%dr_%dw%s_reads %.0f\n",name,cs[i].r,cs[i].w,t,r/e); if(cs[i].w)printf("%s_%dr_%dw%s_writes %.0f\n",name,cs[i].r,cs[i].w,t,w/e);}
 sqlite3_close(d);fprintf(stderr,"sqlite %s errors %lld\n",sqlite3_libversion(),(long long)errs);return 0;}