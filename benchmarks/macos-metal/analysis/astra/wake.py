exec(open('analyze.py').read().split('for m in [')[0].replace('data[m,v][b]=metrics','''
 if fps!=120:continue
 def repeat(x):
  m1=dict(zip(I,x))
  return avg(cov(*zip(*[(z,m1[i+h]) for i,z in m1.items() if i+h in m1]))for h in [600,1200,1800])
 ratio=[l/(T-y)for l,y in zip(L,prev) if T-y>1]
 pred=[rows[0][0]]
 for i in range(1,len(rows)):
  h=T-pred[-1]-rows[i-1][20]
  pred.append(max(-h,.25*h))
 def err(i):
  h=T-rows[i-1][0]-rows[i-1][20]
  return rows[i][0]-max(-h,.25*h)
 II=[i for i in I if i>1 and i!=2041]
 e=[err(i)-err(i-1) for i in II]; gg=[gap(i) for i in II]
 metrics['more']=[sd(e),sd([x-y for x,y in zip(gg,e)]),cov(e,gg),sd(gg),sd([err(i)for i in II]),q([err(i)for i in II],.1),q([err(i)for i in II],.9),sd([x+pred[i]-pred[i-1] for x,i in zip(D[10],I)])]
 data[m,v][b]=metrics'''))
for (m,v),runs in data.items():
 print(m,v,fmt(map(med,zip(*(r['more']for r in runs.values())))))
 if m=='4k120':print('each',[(b,fmt(r['more'][-3:]))for b,r in runs.items()])
