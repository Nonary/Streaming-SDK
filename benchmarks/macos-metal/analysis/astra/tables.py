import csv,statistics as st
rows=list(csv.DictReader(open('runs.csv')))
def table(header,body):
 print('| '+' | '.join(header.split())+' |')
 print('|'+'---|'*len(header.split()))
 for row in body:print('| '+' | '.join(x if isinstance(x,str)else f'{x:.5f}' for x in row)+' |')
 print()
keys=list(dict.fromkeys((r['sample'],r['mode'])for r in rows))
keys.sort()
def vals(s,m,v):
 a=[r for r in rows if (r['sample'],r['mode'],r['variant'])==(s,m,v)]
 return {k:st.fmean(float(r[k])for r in a)for k in list(a[0])[4:]}
def label(s,m):return m+('*' if s=='normal' else '')
def group(h):
 table('mode path '+h,([label(s,m),v]+[vals(s,m,v)[k]for k in h.split()]for s,m in keys for v in 'FMX'))
group('level_now level_prev lag_effect within cross total')
group('release send receive import draw present')
group('mean_work mean_late late_pct p99 no_render_p99 no_release_p99')
pairs=list(csv.DictReader(open('paired.csv')))
def delta(s,m,c):
 x={r['field']:r for r in pairs if (r['sample'],r['mode'],r['comparison'])==(s,m,c)}
 a=lambda k:float(x[k]['mean'])
 return [label(s,m),c,a('total')]+[float(x['total'][k])for k in ('min','max','se')]+[a('release'),a('send'),sum(map(a,['import','draw','present'])),a('total')-sum(map(a,['release','send','import','draw','present']))]
table('mode pair ΔVar minimum maximum SE release send render rest',(delta(s,m,c)for s,m in keys for c in ['M-F','M-X']))
