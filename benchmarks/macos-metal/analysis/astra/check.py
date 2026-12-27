import json,glob,os
from pathlib import Path
R=str(Path(os.environ.get('BENCH_RAW', Path(__file__).resolve().parents[2]/'work/raw')))
from statistics import median
for p in sorted(glob.glob(R+'/results-metal/full/*/*/[FMX]-*0.json')):
 j=json.load(open(p));r=j['rows']
 if 'block5' in p and 'M-4k120' in p:
  print(j['details']['direct'])
  for i in [2007,2008,2009,2027,2028]:
   z=r[i];print(i,z,'tail',z[20]+z[0]-z[22],'unmeasured',z[22]-z[0]-sum(z[2:20:2])-z[24])
print('max abs frame timing difference ns')
print(max(abs(r[20]+r[0]-r[22])for p in glob.glob(R+'/results-metal/full/*/*/[FMX]-*0.json')for r in json.load(open(p))['rows']))
