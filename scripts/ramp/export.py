"""model.pkl nach vocal_model.bin schreiben und die Referenz fuer den Rust-Test ausgeben."""
import pickle,struct,sys,io,contextlib,numpy as np
with contextlib.redirect_stdout(io.StringIO()):
    import train as T
    from feat import logmel
Ps,mu,sd,hi,lo,cl=pickle.load(open("model.pkl","rb"));T.mu,T.sd=mu,sd
out=[mu.astype("<f4").tobytes(),sd.astype("<f4").tobytes()];Q=[]
for W,b,v,c in Ps:
    s=np.float32(np.abs(W).max()/32767);q=np.round(W/s).astype("<i2")
    out+=[struct.pack("<f",s),q.tobytes(),b.astype("<f4").tobytes(),v.astype("<f4").tobytes(),struct.pack("<f",c)];Q.append([q*s,b,v,c])
open(sys.argv[1],"wb").write(b"".join(out));print("bytes",sum(map(len,out)),hi,lo,cl)
# gleiche Auswertung wie in Rust: hoechstens 60 s
for lim in(45,60,90):
    for sp in("valid","test"):
        r=[]
        for s in T.S:
            if s[0]!=sp: continue
            a=T.onset(np.mean([T.prob(P,s[3]) for P in Q],0),hi,lo,cl);r.append((a if a is not None and a<=lim else None,s[5]))
        print(lim,sp,T.score(r))
# Referenz fuer den Rust-Test
R=44100;t=np.arange(R*12)/R
f0=220+6*np.sin(2*np.pi*5*t);ph=2*np.pi*np.cumsum(f0)/R
x=.2*np.sin(2*np.pi*55*t);v=sum(np.sin(k*ph)/k for k in range(1,13))*.2*(.5+.5*np.sin(2*np.pi*3*t))**2
x=(x+np.where(t>=6,v,0)).astype(np.float32)
p=np.mean([T.prob(P,T.feats(logmel(x))) for P in Q],0)
print(len(p),[round(float(p[i]),4) for i in(0,10,20,29,32,40,50,59)])
