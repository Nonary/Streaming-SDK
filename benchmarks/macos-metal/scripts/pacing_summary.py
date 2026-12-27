import json,sys,glob,statistics as st,collections
q=lambda v,p:sorted(v)[min(len(v)-1,int(len(v)*p))]
def one(f):
    r=json.load(open(f));c=r["columns"];g=lambda k:[x[c.index(k)]/1e6 for x in r["rows"]]
    P=1000/r["mode"][2];L=g("present_late_ns");d=[P+b-a for a,b in zip(L,L[1:])];a,e=r["usage_start"],r["usage_end"]
    tb=r["timebase"];s=(e["at_ns"]-a["at_ns"])/1e9
    dl=lambda x,y:((y["user_ticks"]+y["system_ticks"]-x["user_ticks"]-x["system_ticks"])*tb[0]/tb[1]/1e9/s)
    pa,pe=a["player"],e["player"];sa={x["pid"]:x for x in a["vt_services"]}
    sv=[(y["instructions"]-sa[y["pid"]]["instructions"],sa[y["pid"]],y) for y in e["vt_services"] if y["pid"] in sa]
    sv=max(sv,key=lambda t:t[0]) if sv else (0,pa,pa)
    J=(pe["energy_nj"]-pa["energy_nj"]+sv[2]["energy_nj"]-sv[1]["energy_nj"])/1e9/s
    o=dict(sd=st.pstdev(d),p95=q(d,.95),p99=q(d,.99),p1=q(d,.01),max=max(d),lat50=q(L,.5),lat99=q(L,.99),late=100*sum(x>P for x in L)/len(L),
      rel_sd=st.pstdev(g("release_late_ns")),send=st.mean(g("send_wall")),send_sd=st.pstdev(g("send_wall")),
      Pshare=(pe["pinstructions"]-pa["pinstructions"])/max(1,pe["instructions"]-pa["instructions"]),
      cores=dl(pa,pe),svc=dl(sv[1],sv[2]) if sv[0] else 0,W=J)
    D=r["details"].get("drawables")
    if D:
        S=[x[2]/1e6 for x in D];S1=[x for x in S if x>0];sd=[b-a for a,b in zip(S1,S1[1:])]
        o.update(never=100*(len(S)-len(S1))/len(S),block_max=max(x[1] for x in D)/1e6)
        if len(sd)>5:o.update(scr_sd=st.pstdev(sd),scr_p99=q(sd,.99),scr_max=max(sd),scr_lat=st.median(x[2]/1e6-r["details"]["first_due_ns"]/1e6-i*P for i,x in enumerate(D) if x[2]))
    return o
def load(p):
    T=collections.defaultdict(list)
    for f in sorted(glob.glob(p+"/*.json")):
        b,m,n=f.split("/")[-1][:-5].split("-",2);T[m,n].append(one(f))
    return T
if __name__=="__main__":
    T=load(sys.argv[1]);ks=sys.argv[2].split(",") if len(sys.argv)>2 else "sd p95 p99 max lat50 lat99 late rel_sd send send_sd Pshare cores svc W".split()
    print("%-26s n "%"" +" ".join("%7s"%k for k in ks))
    for k,v in sorted(T.items()):print("%-26s %d "%("/".join(k),len(v))+" ".join("%7.3f"%st.median([x.get(j,float('nan')) for x in v]) for j in ks))
