exec(open('analyze.py').read().split('for m in [')[0].replace('data[m,v][b]=metrics','''
 if fps!=120:continue
 def repeat(x):
  m1=dict(zip(I,x))
  return avg(cov(*zip(*[(z,m1[i+h]) for i,z in m1.items() if i+h in m1]))for h in [600,1200,1800])
 ratio=[l/(T-y)for l,y in zip(L,prev) if T-y>1]
 metrics['more']=[repeat(g),repeat(D[2]),repeat(D[0]),repeat(D[10]),cov(D[2],D[2])-repeat(D[2]),q(ratio,.1),med(ratio),q(ratio,.9),avg(.225<x<.275 for x in ratio),avg(x>T for x in prev),sd([x-y for x,y in zip(g,D[13])]),max(G),sd(G),max(r[20]-r[22]+r[0]for r in rows)]
 data[m,v][b]=metrics'''))
for (m,v),runs in data.items():
 print(m,v,fmt(map(med,zip(*(r['more']for r in runs.values())))))
 if m=='4k120':print('each',[(b,fmt(r['more'][-3:]))for b,r in runs.items()])
