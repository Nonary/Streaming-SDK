import json,os,statistics as st,sys
from pathlib import Path
R=Path(os.environ.get("BENCH_WORK", Path(__file__).resolve().parent.parent / "work")).resolve()/"results-metal"
B=[json.load(open(f"{R}/full/block{i}/block.json")) for i in range(1,6)]
X=[json.load(open(f"{R}/full/extra{i}/block.json")) for i in range(6,11)]
ALL=B
S=json.load(open(f"{R}/summary.json"))
med=st.median
out={}
def pd(f,m,a,b):
    B=ALL+(X if f"X-{m}" in X[0]["runs"] else [])

    v=[f(x["runs"][f"{a}-{m}"])-f(x["runs"][f"{b}-{m}"]) for x in B]; return dict(median=med(v),lo=min(v),hi=max(v))
tot=lambda r:r["player"]["cpu_cores"]+r["service"]["cpu_cores"]
mw=lambda k:(lambda r:1000*r[k]["energy_j"]/r["window_s"])
F={"player_cores":lambda r:r["player"]["cpu_cores"],"service_cores":lambda r:r["service"]["cpu_cores"],"total_cores":tot,
 "late_pct":lambda r:100*r["late_fraction"],"fps":lambda r:r["achieved_fps"],
 "player_mW":mw("player"),"service_mW":mw("service"),"total_mW":lambda r:mw("player")(r)+mw("service")(r),
 "player_Minstr_pf":lambda r:r["player"]["instructions"]/r["frames"]/1e6,"service_Minstr_pf":lambda r:r["service"]["instructions"]/r["frames"]/1e6,
 "service_GHz":lambda r:r["service"]["cycles"]/r["service"]["cpu_s"]/1e9,"player_GHz":lambda r:r["player"]["cycles"]/r["player"]["cpu_s"]/1e9,
 "frame_p50":lambda r:r["stages_ms"]["frame_wall"]["p50"],"frame_p95":lambda r:r["stages_ms"]["frame_wall"]["p95"],"frame_p99":lambda r:r["stages_ms"]["frame_wall"]["p99"],
 "load":lambda r:r["other_load_cores_approx"]}
for m in ("1440p60","1440p120","4k60","4k120"):
    B=ALL+(X if f"X-{m}" in X[0]["runs"] else [])
    o=out[m]={"n":len(B)}
    for v in "XFM":
        rs=[b["runs"][f"{v}-{m}"] for b in B]
        o[v]={k:med(map(f,rs)) for k,f in F.items()}
        o[v]["load_range"]=[min(map(F["load"],rs)),max(map(F["load"],rs))]
        o[v]["late_vals"]=[F["late_pct"](r) for r in rs]
        o[v]["stages_mean"]={s:med(r["stages_ms"][s+"_wall"]["mean"] for r in rs) for s in ["send","receive","download","export","update","draw","present"]+(["import"] if v=="M" else [])}
        o[v]["p95s"]={s:med(r["stages_ms"][s+"_wall"]["p95"] for r in rs) for s in ["receive","download","export","update"]+(["import"] if v=="M" else [])}
        o[v]["copy_p95"]=med(r["copy_stage_p95_ms"] for r in rs) if v!="M" else None
        o[v]["warn"]=sum("warning" in r for r in rs)
        if v=="M": o[v]["peak"]=max(r["direct"]["peak_live"] for r in rs); o[v]["imports"]=sum(r["direct"]["imports"] for r in rs)
    o["F-M"]={k:pd(f,m,"F","M") for k,f in F.items() if k!="load"}
    o["M-X"]={k:pd(f,m,"M","X") for k,f in F.items() if k!="load"}
    o["F-X"]={k:pd(f,m,"F","X") for k,f in F.items() if k!="load"}
    o["verdict"]=S["baseline_f_minus_x"][m]["verdict"],S["baseline_f_minus_x"][m]["ambiguous"]
json.dump(out,open("table.json","w"),indent=1)
if __name__=="__main__":
    for m,o in out.items():
        print("##",m,o["n"],o["verdict"])
        for v in "XFM":
            d=o[v]; print(v,{k:round(x,3) for k,x in d.items() if isinstance(x,float)},"load",[round(x,2) for x in d["load_range"]],"warn",d["warn"],"late",[round(x,2) for x in d["late_vals"]])
            print("   mean",{k:round(x,3) for k,x in d["stages_mean"].items()},"p95",{k:round(x,2) for k,x in d["p95s"].items()},d["copy_p95"], d.get("peak"),d.get("imports"))
        for c in ("F-M","M-X","F-X"): print(c,{k:(round(x["median"],3),round(x["lo"],3),round(x["hi"],3)) for k,x in o[c].items() if k in("player_cores","service_cores","total_cores","total_mW","late_pct","frame_p95")})
    print(S["invalid_attempts"],S["status"]); env=[e["idle_busy_before"] for b in ALL+X for e in b["environment"]]; print("idle",min(env),med(env),max(env),[b["attempt"] for b in ALL+X])
