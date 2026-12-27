#!/usr/bin/env python3
"""Reproduces every number in REPORT.md. Stdlib only.  python3 -B proof.py > proof.out"""
import json, glob, math, statistics as st, random
import os
from pathlib import Path
R = Path(os.environ.get('BENCH_RAW', Path(__file__).resolve().parents[2]/'work/raw'))
BLOCKS = ['block1','block2','block3','block4','block5','extra6','extra7','extra8','extra9','extra10']
MODES = ['1440p120','4k120','4k60','1440p60']
STAGES = ['alloc','memcpy','send','receive','download','export','update','import','draw','present']
GROUP = {'release':'r','send':'s','download':'q','export':'q','update':'q','import':'q','draw':'q','present':'q',
         'alloc':'z','memcpy':'z','receive':'z','other':'z','post':'z'}
STALL = ('M','4k120','block5')

def load(v, mode):
    out = []
    for b in BLOCKS:
        for p in sorted(glob.glob(f'{R}/results-metal/full/{b}/attempt-*/{v}-{mode}.json')):
            d = json.load(open(p)); ix = {n:i for i,n in enumerate(d['columns'])}
            rows = d['rows']; c = {'d':d,'block':b,'P':d['details']['period_ns'],'n':len(rows)}
            col = lambda n: [r[ix[n]] for r in rows]
            c['r'] = col('release_late_ns'); c['L'] = col('present_late_ns'); c['F'] = col('frame_wall')
            c['backlog'] = col('backlog'); c['bytes'] = col('unit_bytes')
            c['x'] = {k: col(k+'_wall') for k in STAGES if k+'_wall' in ix}
            c['cpu'] = {k: col(k+'_cpu') for k in STAGES if k+'_cpu' in ix}; c['Fcpu']=col('frame_cpu')
            n = c['n']
            c['x']['other'] = [c['F'][i]-sum(x[i] for x in c['x'].values()) for i in range(n)]   # o_i
            c['x']['post'] = [c['L'][i]-c['r'][i]-c['F'][i] for i in range(n)]                    # u_i
            c['x']['release'] = c['r']
            c['unit'] = [(1+d['warmup_frames']+i) % d['clip_units'] for i in range(n)]
            out.append(c)
    return out
ALL = {(v,m): load(v,m) for m in MODES for v in 'FMX'}
ms = lambda ns: ns/1e6
def cov(a,b):
    n=len(a); ma=sum(a)/n; mb=sum(b)/n
    return sum((x-ma)*(y-mb) for x,y in zip(a,b))/n
def pct(x,q):
    s=sorted(x); k=(len(s)-1)*q/100; f=int(k); c=min(f+1,len(s)-1); return s[f]+(s[c]-s[f])*(k-f)
mean=lambda x: sum(x)/len(x)
def sdev(x): return st.stdev(x) if len(x)>1 else 0.0
def good(v,m): return [c for c in ALL[(v,m)] if (v,m,c['block'])!=STALL]

print('='*100); print('SECTION 1  identity checks on every row of every paced run (ns)')
tot=0; omin=10**18; omax=0; umin=10**18; umax=-10**18; viol=0; nb=0; hw=[]; rmin=10**18; bcol=0; g0=[]; sumres=0
for key,runs in ALL.items():
    for c in runs:
        n=c['n']; P=c['P']; L=c['L']; r=c['r']
        for i in range(n):
            tot+=1
            comp=sum(c['x'][k][i] for k in c['x'])
            sumres=max(sumres,abs(comp-L[i]))
            o=c['x']['other'][i]; u=c['x']['post'][i]
            omin=min(omin,o); omax=max(omax,o); umin=min(umin,u); umax=max(umax,u)
            rmin=min(rmin,r[i]); bcol+= c['backlog'][i]!=max(r[i],0)//P
            if i and L[i-1]>P:
                nb+=1; e=r[i]-(L[i-1]-P); hw.append(e); viol+= e < -1
        gsum=(n-1)*P+L[-1]-L[0]
        g0.append(c['d']['elapsed_ns']-gsum)
print(f'rows {tot}; max |L - (r + sum stages + o + u)| = {sumres} ns (o,u are the two remainders, so this is arithmetic only)')
print(f'o_i = frame_wall - timed stages: min {omin} max {omax} ns  (must be >= 0: timed stages are disjoint parts of the frame)')
print(f'u_i = L - r - frame_wall: min {umin} max {umax} ns  (clock reads around the frame; bounded by code between them)')
print(f'release r_i: min {rmin} ns (must be >= 0); backlog column != floor(r/P) on {bcol} rows')
print(f'backlog rows (L[i-1] > P): {nb}; r_i - (L[i-1]-P) = h_i+w_i: min {min(hw)} median {st.median(hw)} p99 {pct(hw,99):.0f} max {max(hw)} ns; violations(<-1ns) {viol}')
print(f'elapsed_ns - sum_(i>=1)(P + dL_i) = implied first gap g_0: min {ms(min(g0)):.3f} max {ms(max(g0)):.3f} ms over {len(g0)} runs (independent clock check; includes <= N ns of due rounding)')

def groups(c):
    g={}
    for k,x in c['x'].items():
        t=g.setdefault(GROUP[k],[0]*c['n'])
        for i,v in enumerate(x): t[i]+=v/1e6
    return g
NAMES=['r','s','q','z']
TERMS=[f'V_{k}' for k in NAMES]+[f'A_{k}' for k in NAMES]+[f'X_{a}{b}' for i,a in enumerate(NAMES) for b in NAMES[i+1:]]
def terms(c):
    """Exact split of Var(g)=Var(dL). V_k=C+kk + C-kk (level), A_k=-2*G_kk (lag-1), X_kl = 2(C+kl + C-kl - G_kl - G_lk)."""
    g=groups(c); T={}
    for k in NAMES:
        a=g[k][1:]; b=g[k][:-1]
        T[f'V_{k}']=cov(a,a)+cov(b,b); T[f'A_{k}']=-2*cov(a,b)
    for i,k in enumerate(NAMES):
        for l in NAMES[i+1:]:
            ka=g[k][1:]; kb=g[k][:-1]; la=g[l][1:]; lb=g[l][:-1]
            T[f'X_{k}{l}']=2*(cov(ka,la)+cov(kb,lb)-cov(ka,lb)-cov(la,kb))
    L=[v/1e6 for v in c['L']]; dL=[b-a for a,b in zip(L,L[1:])]
    T['sum']=sum(T[t] for t in TERMS); T['Var_g']=cov(dL,dL); T['resid']=T['Var_g']-T['sum']
    T['mean_L']=mean(L); T['sd_L']=math.sqrt(cov(L,L)); T['late']=mean([v>c['P'] for v in c['L']])
    gp=[c['P']/1e6+x for x in dL]
    for q in (50,95,99): T[f'p{q}']=pct(gp,q)
    T['max']=max(gp); T['sd_g']=math.sqrt(T['Var_g']); T['z99']=(T['p99']-c['P']/1e6)/T['sd_g']
    return T
TT={k:{c['block']:terms(c) for c in runs} for k,runs in ALL.items()}
print('\n'+'='*100); print('SECTION 2  Var(g) terms, ms^2, mean over runs (sd over runs).  r=release s=send q=copies+import+draw+present z=rest')
print('           V_k = level (about 2*var), A_k = -2*lag-1 autocovariance, X_kl = all covariance between k and l (lag 0 and lag 1)')
print('           M-4k120 excludes the block5 run with the 90 ms stall; shown separately below')
for m in MODES:
    print(f'--- {m}')
    print('term      '+''.join(f'{v:>22s}' for v in 'FMX'))
    for t in TERMS+['sum','Var_g','resid']:
        line=f'{t:9s} '
        for v in 'FMX':
            vals=[T[t] for b,T in TT[(v,m)].items() if (v,m,b)!=STALL]
            line+=f'{mean(vals):12.4f} ({sdev(vals):.4f}) ' if t!='resid' else f'{max(abs(x) for x in vals):12.1e} (max abs)  '
        print(line)
T=TT[('M','4k120')]['block5']; print('M-4k120 block5 (stall run): Var_g %.3f, sd %.3f; '%(T['Var_g'],T['sd_g'])+' '.join(f'{t}={T[t]:.3f}' for t in TERMS))

def paired(a,b,m,t):
    bl=[x for x in TT[(a,m)] if x in TT[(b,m)] and (a,m,x)!=STALL and (b,m,x)!=STALL]
    d=[TT[(a,m)][x][t]-TT[(b,m)][x][t] for x in bl]
    return mean(d), sdev(d)/math.sqrt(len(d)), len(d)
print('\n'+'='*100); print('SECTION 3  exact decomposition of Var(g_A)-Var(g_B), ms^2: mean of per-block differences +- standard error; * = |d| > 3 SE')
for a,b in (('M','F'),('M','X'),('X','F')):
    print(f'--- {a} - {b}')
    print('term      '+''.join(f'{m:>24s}' for m in MODES))
    for t in TERMS+['Var_g']:
        line=f'{t:9s} '
        for m in MODES:
            d,se,n=paired(a,b,m,t); line+=f'{d:+10.4f} +-{se:.4f}{"*" if abs(d)>3*se else " "} n={n} '
        print(line)

# content-locked / residual split of send
print('\n'+'='*100); print('SECTION 3b  send split: s_i = m(u_i) + e_i, m(u) = mean over the runs of that variant at clip unit u.  Var(ds)=Var(dm)+Var(de)+2Cov(dm,de)  [ms^2, mean over runs]')
PROF={}; CPROF={}
for (v,m) in ALL:
    acc={}; cacc={}
    for c in good(v,m):
        for i,u in enumerate(c['unit']):
            acc.setdefault(u,[]).append(c['x']['send'][i]/1e6); cacc.setdefault(u,[]).append(c['cpu']['send'][i]/1e6)
    PROF[(v,m)]={u:mean(x) for u,x in acc.items()}; CPROF[(v,m)]={u:mean(x) for u,x in cacc.items()}
SPL={}
for m in MODES:
    for v in 'FMX':
        o=[]
        for c in good(v,m):
            s=[x/1e6 for x in c['x']['send']]; det=[PROF[(v,m)][u] for u in c['unit']]; res=[a-b for a,b in zip(s,det)]
            d=lambda x:[b-a for a,b in zip(x,x[1:])]
            cres=[c['cpu']['send'][i]/1e6-CPROF[(v,m)][u] for i,u in enumerate(c['unit'])]
            vr=cov(res,res); vc=cov(cres,cres)
            o.append(dict(block=c['block'],Vdm=cov(d(det),d(det)),Vde=cov(d(res),d(res)),X=2*cov(d(det),d(res)),Vds=cov(d(s),d(s)),
                          var_m=cov(det,det),var_e=vr,ac_e=cov(res[1:],res[:-1])/vr, mean_s=mean(s), mean_cpu=mean(c['cpu']['send'])/1e6,
                          r_e_cpu=cov(res,cres)/math.sqrt(vr*vc), slope_e_cpu=cov(res,cres)/vc))
        SPL[(v,m)]=o
        f=lambda k: mean([x[k] for x in o])
        print(f'{m:9s} {v}: Var(ds) {f("Vds"):.4f} = Var(dm) {f("Vdm"):.4f} + Var(de) {f("Vde"):.4f} + cross {f("X"):+.4f} | var m {f("var_m"):.3f} var e {f("var_e"):.3f} ac1(e) {f("ac_e"):.2f}')
for a,b in (('M','F'),('M','X')):
    for m in MODES:
        line=f'{a}-{b} {m:9s}'
        for k in ('Vdm','Vde','X'):
            bl=[x['block'] for x in SPL[(a,m)] if any(y['block']==x['block'] for y in SPL[(b,m)])]
            d=[next(x[k] for x in SPL[(a,m)] if x['block']==q)-next(x[k] for x in SPL[(b,m)] if x['block']==q) for q in bl]
            line+=f'  {k} {mean(d):+.4f}+-{sdev(d)/math.sqrt(len(d)):.4f}'
        print(line)

print('\n'+'='*100); print('SECTION 4  level versus increments (ms); mean over runs')
print('cell          mean L   sd L   (P-meanL)/sdL   late%   sd g    p50 g   p95 g   p99 g   max g  (p99-P)/sd_g')
for m in MODES:
    for v in 'FMX':
        vals=[T for b,T in TT[(v,m)].items() if (v,m,b)!=STALL]; f=lambda k: mean([T[k] for T in vals]); P=ALL[(v,m)][0]['P']/1e6
        print(f'{m:9s} {v}  {f("mean_L"):7.3f} {f("sd_L"):6.3f} {(P-f("mean_L"))/f("sd_L"):10.2f} {100*f("late"):10.2f} {f("sd_g"):7.3f} {f("p50"):7.3f} {f("p95"):7.3f} {f("p99"):7.3f} {f("max"):7.3f} {f("z99"):8.2f}')
print('\nTail: rows with g >= p99(g) of their run. Mean of each group increment over those rows sums to the mean tail excess E[g-P | tail] (exact). ms')
for m in ['1440p120','4k120','4k60']:
    sets={}
    for v in 'FMX':
        acc={k:[] for k in NAMES}; ex=[]; per=[]
        for c in good(v,m):
            g=groups(c); L=[x/1e6 for x in c['L']]; dL=[b-a for a,b in zip(L,L[1:])]; thr=pct(dL,99)
            idx=[i for i,x in enumerate(dL) if x>=thr]; per.append(set(c['unit'][i+1] for i in idx))
            for k in NAMES: acc[k].append(mean([g[k][i+1]-g[k][i] for i in idx]))
            ex.append(mean([dL[i] for i in idx]))
        cnt={}
        for s in per:
            for u in s: cnt[u]=cnt.get(u,0)+1
        core=set(u for u,n in cnt.items() if n>=len(per)-1); sets[v]=core
        print(f'{m:9s} {v}: tail excess {mean(ex):.3f} = '+' + '.join(f'{k} {mean(acc[k]):+.3f}' for k in NAMES)+f' | clip units in the tail of all-but-one runs: {len(core)} of about {len(per[0])} tail rows per run')
    print(f'          tail units shared F&M {len(sets["F"]&sets["M"])}, M&X {len(sets["M"]&sets["X"])}')

print('\n'+'='*100); print('SECTION 5  physical model tests')
def usage(c):
    d=c['d']; a=d['usage_start']; b=d['usage_end']; k=d['timebase'][0]/d['timebase'][1]; n=c['n']
    def one(x,y):
        cpu=((y['user_ticks']+y['system_ticks'])-(x['user_ticks']+x['system_ticks']))*k
        cyc=y['cycles']-x['cycles']
        return dict(cpu_ms=cpu/1e6/n, ghz=cyc/cpu if cpu else 0, pfrac=(y['pcycles']-x['pcycles'])/cyc if cyc else 0, minstr=(y['instructions']-x['instructions'])/n/1e6)
    p=one(a['player'],b['player']); s0={s['pid']:s for s in a['vt_services']}
    vt=max((one(s0[s['pid']],s) for s in b['vt_services'] if s['pid'] in s0), key=lambda o:o['cpu_ms'])
    return p,vt
print('5a. counters per cell (mean over runs): P-core share of cycles, clock, instructions, CPU ms per frame; send wall and send-path CPU')
print('cell          player: Pshare  GHz  Minstr/f cpu ms/f | VT service: Pshare GHz Minstr/f cpu ms/f | send wall  send cpu  C=send cpu+VT cpu  H=wall-C   idle before frame')
CELL={}
for m in MODES:
    for v in 'FMX':
        us=[usage(c) for c in good(v,m)]; f=lambda j,k: mean([u[j][k] for u in us])
        sw=mean([x['mean_s'] for x in SPL[(v,m)]]); sc=mean([x['mean_cpu'] for x in SPL[(v,m)]]); C=sc+f(1,'cpu_ms')
        idle=mean([mean([max(0,c['P']-x)/1e6 for x in c['L']]) for c in good(v,m)])
        T=[t for b,t in TT[(v,m)].items() if (v,m,b)!=STALL]
        CELL[(v,m)]=dict(p=f(0,'pfrac'),sw=sw,C=C,H=sw-C,idle=idle,Vr=mean([t['V_r']+t['A_r'] for t in T]),Vs=mean([t['V_s']+t['A_s'] for t in T]),Vg=mean([t['Var_g'] for t in T]),ghz=f(0,'ghz'))
        print(f'{m:9s} {v}   {f(0,"pfrac"):6.2f} {f(0,"ghz"):5.2f} {f(0,"minstr"):7.2f} {f(0,"cpu_ms"):7.3f}   | {f(1,"pfrac"):6.2f} {f(1,"ghz"):5.2f} {f(1,"minstr"):6.2f} {f(1,"cpu_ms"):7.3f}       | {sw:7.3f} {sc:8.3f} {C:10.3f} {sw-C:14.3f} {idle:10.2f}')
print('\n5b. Prediction P2: send wall difference between variants = send-path CPU time difference (slope 1, same mode)')
dx=[];dy=[]
for m in MODES:
    for v in 'MX':
        a=CELL[(v,m)]; b=CELL[('F',m)]; dx.append(a['C']-b['C']); dy.append(a['sw']-b['sw'])
        print(f'  {m:9s} {v}-F: d send wall {a["sw"]-b["sw"]:+.3f} ms, d CPU {a["C"]-b["C"]:+.3f} ms, unexplained {a["sw"]-b["sw"]-(a["C"]-b["C"]):+.3f}')
print(f'  through-origin slope {sum(x*y for x,y in zip(dx,dy))/sum(x*x for x in dx):.3f}; rms unexplained {math.sqrt(mean([(y-x)**2 for x,y in zip(dx,dy)])):.3f} ms; H per resolution: '+', '.join(f'{v}-{m} {CELL[(v,m)]["H"]:.2f}' for m in MODES for v in 'FMX'))
print('\n5c. Prediction P3: within a run, the non-content part of send wall follows the non-content part of send CPU (per frame). r and slope, mean over runs')
for m in MODES:
    print('  '+m+': '+'; '.join(f'{v} r {mean([x["r_e_cpu"] for x in SPL[(v,m)]]):.2f} slope {mean([x["slope_e_cpu"] for x in SPL[(v,m)]]):.2f} (predicted about C/send_cpu = {CELL[(v,m)]["C"]/mean([x["mean_cpu"] for x in SPL[(v,m)]]):.2f})' for v in 'FMX'))
print('\n5d. Prediction P4: content profile. m_A(u) regressed on m_F(u) over the 600 clip units; slope^2 * Var(dm_F) predicts Var(dm_A)')
for m in MODES:
    for v in 'MX':
        us=sorted(PROF[('F',m)]); x=[PROF[('F',m)][u] for u in us]; y=[PROF[(v,m)][u] for u in us]
        b=cov(x,y)/cov(x,x); r=cov(x,y)/math.sqrt(cov(x,x)*cov(y,y))
        cx=[CPROF[('F',m)][u] for u in us]; cy=[CPROF[(v,m)][u] for u in us]
        dd=[a-b_ for a,b_ in zip(y,x)]; dc=[a-b_ for a,b_ in zip(cy,cx)]
        r2=cov(dd,dc)/math.sqrt(cov(dd,dd)*cov(dc,dc)); b2=cov(dd,dc)/cov(dc,dc)
        vF=mean([o['Vdm'] for o in SPL[('F',m)]]); vA=mean([o['Vdm'] for o in SPL[(v,m)]])
        print(f'  {m:9s} {v} on F: slope {b:.3f} intercept {mean(y)-b*mean(x):.3f} r {r:.3f}; predicted Var(dm) {b*b*vF:.3f} measured {vA:.3f} (F {vF:.3f}); per-unit (m_{v}-m_F) vs (cpu_{v}-cpu_F): r {r2:.2f} slope {b2:.2f}')
print('\n5e. Cells ordered by P-core share: own send term, own release term, Var(g) (ms^2), mean idle before a frame (ms)')
for (v,m),c in sorted(CELL.items(), key=lambda kv:-kv[1]['p']):
    print(f'  {m:9s} {v} Pshare {c["p"]:.2f} GHz {c["ghz"]/1:.2f}  send {c["Vs"]:.3f}  release {c["Vr"]:.3f}  Var_g {c["Vg"]:.3f}  idle {c["idle"]:.2f}  mean send {c["sw"]:.2f}')

print('\n'+'='*100); print('SECTION 6  what a fixed 165 Hz display would show (model: a frame appears at the first refresh after present returns; a frame replaced before a refresh is never shown).')
print('           40 random refresh phases per run; display asleep during the runs, so this is a model, not a measurement')
random.seed(1)
for m in ['1440p120','4k120']:
    for v in 'FMX':
        drop=[];rep3=[];sdv=[];ideal=[]
        for c in good(v,m):
            P=c['P']/1e6; Rt=[i*P+c['L'][i]/1e6 for i in range(c['n'])]; I=[i*P+mean(c['L'])/1e6 for i in range(c['n'])]
            T=1000/165
            for ph in [random.random()*T for _ in range(40)]:
                def sim(times):
                    slot=[math.floor((t-ph)/T)+1 for t in times]
                    shown=sorted(set(slot)); gaps=[b-a for a,b in zip(shown,shown[1:])]
                    return 1-len(shown)/len(slot), mean([g>=3 for g in gaps]), st.pstdev(gaps)*T
                a=sim(Rt); b=sim(I); drop.append(a[0]); rep3.append(a[1]); sdv.append(a[2]); ideal.append(b)
        print(f'{m:9s} {v}: frames never shown {100*mean(drop):.2f}% (perfectly even source: {100*mean([x[0] for x in ideal]):.2f}%), on-screen holds of 3+ refreshes {100*mean(rep3):.3f}% (even: {100*mean([x[1] for x in ideal]):.3f}%), sd of on-screen interval {mean(sdv):.3f} ms (even: {mean([x[2] for x in ideal]):.3f})')

print('\n'+'='*100); print('SECTION 7  the stall and the once-per-run CPU event')
c=[c for c in ALL[('M','4k120')] if c['block']=='block5'][0]; i=2008
print('M-4k120 block5 row 2008 (ms):', {k:round(c['x'][k][i]/1e6,3) for k in c['x']}, 'cpu:', {k:round(c['cpu'][k][i]/1e6,3) for k in c['cpu']})
ev={}
for (v,m),runs in ALL.items():
    for c in runs:
        w=c['d']['warmup_frames']
        for k in ['alloc','receive','download','export','update','import','draw','present']:
            if k not in c['x'] or (k=='update' and m=='1440p60'): continue
            med=st.median(c['x'][k]); 
            for i,x in enumerate(c['x'][k]):
                if x>med+1.2e6: ev.setdefault((v,m),[]).append((c['block'],i,round((w+i)*c['P']/1e9,1),k,round(x/1e6,2),round(c['cpu'][k][i]/1e6,2)))
for k in sorted(ev): print(k, len(ALL[k]),'runs:', ev[k])

print('\nEvent position: a "receive" event with u_i (post) about -receive ran in the second avcodec_receive_frame call, after present returned')
for (v,m),runs in sorted(ALL.items()):
    for c in runs:
        for i,x in enumerate(c['x']['receive']):
            if x>1.2e6: print(f'  {v}-{m} {c["block"]} row {i}: receive {x/1e6:.2f} ms, u_i {c["x"]["post"][i]/1e6:.2f} ms, draw {c["x"]["draw"][i]/1e6:.2f}, present {c["x"]["present"][i]/1e6:.2f}')
tot={v:sum(c['n'] for (a,m),runs in ALL.items() if a==v for c in runs) for v in 'FMX'}
print('frames measured per variant:',tot,'; stalls over 20 ms in any stage:',{v:sum(1 for (a,m),runs in ALL.items() if a==v for c in runs for k in STAGES if k in c['x'] for x in c['x'][k] if x>20e6) for v in 'FMX'})

print('\n'+'='*100); print('SECTION 5f  release model: r_i = a + c*sleep_i + eta_i on rows that slept (sleep_i = P - L[i-1] > 0.2 ms). ms, mean over runs')
print('cell          rows%   mean sleep  mean r   c (slope)   a      r^2    Var(eta)   Var(r)   gap floor: min g, min W, share of g < 1000/165 ms')
for m in MODES:
    for v in 'FMX':
        o=[]
        for c in good(v,m):
            P=c['P']; xs=[];ys=[]
            for i in range(1,c['n']):
                sl=(P-c['L'][i-1])/1e6
                if sl>0.2: xs.append(sl); ys.append(c['r'][i]/1e6)
            b=cov(xs,ys)/cov(xs,xs); a=mean(ys)-b*mean(xs); res=[y-a-b*x for x,y in zip(xs,ys)]
            L=c['L']; g=[(P+L[i]-L[i-1])/1e6 for i in range(1,c['n'])]; W=[(L[i]-c['r'][i])/1e6 for i in range(c['n'])]
            o.append((100*len(xs)/(c['n']-1),mean(xs),mean(ys),b,a,1-cov(res,res)/cov(ys,ys),cov(res,res),cov(ys,ys),min(g),min(W),100*mean([x<1000/165 for x in g])))
        print(f'{m:9s} {v} '+' '.join(f'{mean([x[j] for x in o]):9.3f}' for j in range(11)))
