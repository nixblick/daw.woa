"""Merkmale aus den Datensaetzen rechnen (siehe README.md). Ergebnis: feat.pkl im Datenordner."""
import numpy as np,subprocess,glob,os,sys,re
from multiprocessing import Pool
R=44100;N=2048;H=882;B=32;SEC=150
B0=os.environ.get("WOA_RAMP_DATA","data").rstrip("/")+"/"
def mel(f):return 2595*np.log10(1+f/700)
def bank():
    e=700*(10**(np.linspace(mel(100),mel(8000),B+2)/2595)-1);f=np.arange(N//2+1)*R/N
    W=np.zeros((B,N//2+1))
    for b in range(B):
        a,c,d=e[b:b+3];W[b]=np.clip(np.minimum((f-a)/(c-a),(d-f)/(d-c)),0,None)
        W[b]/=W[b].sum()
    return W.astype(np.float32)
W=bank();win=np.hanning(N+1)[:N].astype(np.float32)
def logmel(x):
    k=(len(x)-N)//H+1;o=np.empty((k,B),np.float32)
    for s in range(0,k,512):
        i=np.arange(s,min(k,s+512))[:,None]*H+np.arange(N)
        P=np.abs(np.fft.rfft(x[i]*win,axis=1))**2
        o[s:s+512]=10*np.log10(P@W.T+1e-7)
    return o
def rd(p):
    x=np.frombuffer(subprocess.run(["ffmpeg","-v","error","-i",p,"-t",str(SEC),"-ac","2","-ar",str(R),"-f","f32le","-"],capture_output=True).stdout,np.float32).reshape(-1,2)
    return x.mean(1)
def lab(p):
    r=[]
    for l in open(p,errors="replace").read().replace("nosing0.000","nosing\n0.000").replace("sing0.000","sing\n0.000").splitlines():
        t=l.split()
        if len(t)>=3: r.append((float(t[0]),float(t[1]),t[2]!="nosing"))
    return r
def job(a):
    s,sp,p,l=a
    try: return (sp,s,os.path.basename(p),p,logmel(rd(p)),lab(l))
    except Exception as e: print("ERR",p,e);return None
jobs=[]
for s,root,ext in (("jam","jam/jamendo/",""),("ele","ele/Electrobyte/",".txt")):
    for sp in("train","valid","test"):
        for n in open(B0+root+"filelists/"+sp+ext,errors="replace").read().splitlines():
            n=n.strip()
            if not n: continue
            st=os.path.splitext(os.path.basename(n))[0]
            p=[q for q in glob.glob(B0+root+"audio/**/*",recursive=True) if os.path.splitext(os.path.basename(q))[0]==st]
            l=B0+root+"labels/"+st+".lab"
            if p and os.path.exists(l): jobs.append((s,sp,p[0],l))
            else: print("fehlt",s,sp,n)
if __name__=="__main__":
    with Pool(4) as po: r=[x for x in po.imap(job,jobs) if x]
    import pickle;pickle.dump(r,open(B0+"feat.pkl","wb"));print(len(r))
    import collections;print(collections.Counter((a[1],a[0]) for a in r))
