from pathlib import Path
import os
import csv,json,statistics as st,math
from collections import defaultdict
from itertools import combinations_with_replacement
names='tick release alloc copy send receive download export update import draw present other'.split()
avg=st.fmean
def q(x):return sorted(x)[math.ceil(.99*len(x))-1]
def fmt(a):return ' '.join('%.6f'%x for x in a)
def summary(a):return [avg(a),min(a),max(a),st.stdev(a)/math.sqrt(len(a))]
def due(i):return (i+j['warmup_frames'])*10**9//fps
def parts(i,r):
 z=[due(i)-i*(10**9//fps),r[0],r[2],r[4],r[6],r[8],r[10],r[12],r[14],r[24],r[16],r[18]]
 return z+[r[22]-sum(z[1:])]
def dot(x,y):return sum(a*b for a,b in zip(x,y))
def covnum(x,y):return len(x)*dot(x,y)-sum(x)*sum(y)
runs=defaultdict(dict)
nrow=ngap=worst=back=0
matrix=open('matrix.csv','w');out=csv.writer(matrix);out.writerow('sample mode block variant a b now prev now_prev prev_now pair_total'.split())
runfile=open('runs.csv','w');rf=csv.writer(runfile)
fields=names+'total level_now level_prev lag_effect within cross mean_work mean_late late_pct p99 no_render_p99 no_release_p99 replay_sd ratio'.split()
rf.writerow(['sample','mode','block','variant']+fields)
paths=sorted(Path(os.environ.get('BENCH_RAW', Path(__file__).resolve().parents[2]/'work/raw')).joinpath('results-metal/full').glob('*/*/[FMX]-*0.json'))
for p in paths:
 v,m=p.stem.split('-');j=json.load(p.open());b=int(p.parents[1].name.replace('block','').replace('extra',''));fps=120 if m.endswith('120')else 60
 R=[r+[0,0]for r in j['rows']];Z=[parts(i,r)for i,r in enumerate(R)];T=10**9//fps
 G=[due(i)+r[22]-due(i-1)-R[i-1][22]for i,r in enumerate(R)]
 assert all(sum(z[1:])==r[22] and r[1]==max(0,r[0])//T for z,r in zip(Z,R))
 nrow+=len(R);ngap+=len(R)-1;back+=sum(r[1]>0 for r in R)
 worst=max(worst,max(abs(G[i]-T-sum(Z[i])+sum(Z[i-1]))for i in range(1,len(R))))
 for s in (['full','normal'] if m=='4k120' else ['full']):
  I=[i for i in range(1,len(R)) if not(s=='normal' and b==5 and 2008<=i<=2040)]
  A=list(zip(*(Z[i]for i in I)));B=list(zip(*(Z[i-1]for i in I)))
  g=[G[i]for i in I];den=len(I)**2*10**12
  shares=[0]*len(names);agg=[0]*5
  for a,c in combinations_with_replacement(range(len(names)),2):
   w=1 if a==c else 2
   aa,bb,ab,ba=t=[covnum(x,y) for x,y in [(A[a],A[c]),(B[a],B[c]),(A[a],B[c]),(B[a],A[c])]]
   h=aa+bb-ab-ba
   shares[a]+=h
   if a!=c:shares[c]+=h
   agg[0]+=w*aa;agg[1]+=w*bb;agg[2]-=w*(ab+ba);agg[3+(a!=c)]+=w*h
   out.writerow([s,m,b,v,names[a],names[c]]+[x/den for x in t+[w*h]])
  total=covnum(g,g)
  assert total==sum(shares)==sum(agg[:3])==sum(agg[3:])
  def removed(K):return q([G[i]-sum(Z[i][k]-Z[i-1][k]for k in K)for i in I])/1e6
  ratio=st.median(R[i][0]/(T-R[i-1][22])for i in I if T-R[i-1][22]>1e6)
  if b==1 and v=='F': alpha=ratio
  # paths sorted by block and then filename, store calibration by mode
  if b==1 and v=='F':globals()['alpha'+m]=alpha
  pred=[R[0][0]]
  for i in range(1,len(R)):
   h=due(i)-due(i-1)-pred[-1]-R[i-1][20]
   pred.append(max(-h,globals()['alpha'+m]*h))
  sim=[G[i]-R[i][0]+R[i-1][0]+pred[i]-pred[i-1] for i in I]
  vals=[x/den for x in shares+[total]+agg]+[avg(R[i][20]for i in I)/1e6,avg(R[i][22]for i in I)/1e6,100*avg(R[i][22]>T for i in I),q(g)/1e6,removed([9,10,11]),removed([1]),st.pstdev(sim)/1e6,ratio]
  runs[s,m,v][b]=vals;rf.writerow([s,m,b,v]+vals)
matrix.close();runfile.close()
print(nrow,ngap,back,worst)
with open('paired.csv','w')as f:
 w=csv.writer(f);w.writerow('sample mode comparison field mean min max se'.split())
 for s,m in sorted(set(k[:2]for k in runs)):
  print(s,m)
  for v in 'FMX':
   r=runs[s,m,v];a=list(map(avg,zip(*r.values())))
   print(v,fmt(a[:13]),'|',fmt(a[13:19]),'|',fmt(a[19:25]))
   print('model',v,fmt([globals()['alpha'+m],avg(x[13]**.5 for b,x in r.items()if b>1),avg(x[-2]for b,x in r.items()if b>1)]))
  for u in 'FX':
   for k,name in enumerate(fields):
    d=[x[k]-runs[s,m,u][b][k]for b,x in runs[s,m,'M'].items()]
    w.writerow([s,m,'M-'+u,name]+summary(d))
    if name in ['total','release','send','p99','update','import','draw','present']:print('M-'+u,name,fmt(summary(d)))
