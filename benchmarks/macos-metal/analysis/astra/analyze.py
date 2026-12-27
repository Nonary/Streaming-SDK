from pathlib import Path
import os
import json,math
from statistics import fmean as avg,median as med
from collections import defaultdict
def cov(a,b):return avg(x*y for x,y in zip(a,b))-avg(a)*avg(b)
def sd(a):return max(0,cov(a,a))**.5
def q(a,p):return sorted(a)[math.ceil(len(a)*p)-1]
def fmt(a):return ' '.join('%.4f'%x for x in a)
data=defaultdict(dict)
for p in sorted(Path(os.environ.get('BENCH_RAW', Path(__file__).resolve().parents[2]/'work/raw')).joinpath('results-metal/full').glob('*/*/[FMX]-*0.json')):
 v,m=p.stem.split('-'); j=json.load(p.open());b=int(p.parents[1].name.replace('block','').replace('extra',''))
 fps=120 if m.endswith('120') else 60
 T=1000/fps
 rows=[list(x/1e6 for x in r)+[0,0] for r in j['rows']]
 assert len(rows)==j['submitted']==j['decoded']==j['frames']
 assert j['details']['renderer']=='metal'
 P=[r[22] for r in rows];W=[r[20] for r in rows]
 def gap(i):return P[i]-P[i-1]+(((i+j['warmup_frames'])*10**9//fps)-((i+j['warmup_frames']-1)*10**9//fps))/1e6
 G=[gap(i) for i in range(1,len(P))]
 if max(G)>25:print('event',p,max(G),G.index(max(G))+1,[(i,round(P[i],2))for i in range(2008,2036)])
 d=lambda k:j['usage_end']['player'][k]-j['usage_start']['player'][k]
 ghz=d('cycles')/((d('user_ticks')+d('system_ticks'))*125/3)
 a=[sd(G),*[q(G,u)for u in [.5,.95,.99,1]],*[q(W,u)for u in [.5,.95,.99]],100*avg(x>T for x in P),ghz,d('pcycles')/d('cycles'),max(r[16] for r in rows),max(r[18] for r in rows)]
 I=[i for i in range(1,len(rows)) if not (b==5 and m=='4k120' and v=='M' and 2008<=i<=2040)]
 def parts(r):
  z=[r[0],r[2]+r[4],r[6],r[8],r[10]+r[12]+r[14],r[24],r[16],r[18]]
  return z+[r[22]-sum(z),r[22],r[22]-r[0],r[7],r[6]-r[7],r[16]+r[18]+r[24],r[23]]
 A=list(zip(*(parts(rows[i])for i in I)));B=list(zip(*(parts(rows[i-1])for i in I)))
 D=[[x-y for x,y in zip(a1,b1)] for a1,b1 in zip(A,B)]
 g=D[9]; L=A[0]; prev=B[9]
 groups=[[x for x,y in zip(L,prev)if lo<=T-y<lo+.5] for lo in [0,1,2,3,4,5,6]]
 metrics=dict(raw=a,sd=[sd(g),sd(D[0]),sd(D[10]),sd(D[2]),sd(D[13]),cov(D[0],D[10])*2,sd(D[11]),sd(D[12])],share=[cov(x,g)for x in D],own=[cov(x,x)for x in D],lag=[cov(x,y) for x,y in zip(A,B)],level=[sd(x)for x in A],mean=list(map(avg,A)),slack=[q(t,.95) if len(t)>=20 else -1 for t in groups],cross=[cov(A[0],A[10]),cov(B[0],B[10]),cov(A[0],B[10]),cov(B[0],A[10]),cov(A[0],prev),cov(A[2],B[2])])
 data[m,v][b]=metrics
for m in ['1440p120','4k120','1440p60','4k60']:
 print(m)
 for k in ['raw','sd','share','own','lag','level','mean','slack','cross']:
  for v in 'FMX':
   runs=data[m,v]
   print(k,v,fmt(map(med,zip(*(r[k] for r in runs.values())))))
 for k,n in [('raw',0),('raw',3),('sd',0),('sd',1),('sd',2),('share',0),('share',2)]:
  for v,u in ['MF','MX']:
   print(k,n,v+u,fmt(data[m,v][b][k][n]-data[m,u][b][k][n] for b in sorted(data[m,v])))
