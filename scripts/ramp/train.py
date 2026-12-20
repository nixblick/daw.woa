"""Netz trainieren, Schwellen auf valid waehlen, auf test messen (siehe README.md)."""
import pickle,os,re,numpy as np,sys
D=pickle.load(open(os.path.join(os.environ.get("WOA_RAMP_DATA","data"),"feat.pkl"),"rb"))
HOP=.02;ST=10;C=25 # Schritt 0,2 s; Fenster +-0,5 s
def feats(L):
    L=L.astype(np.float32);g=L.mean(1);m=L[g>g.max()-50]; ref=m.mean(0)
    X=L-ref
    d=np.abs(np.diff(L,axis=0,prepend=L[:1]))
    def cs(a):return np.vstack([np.zeros((1,a.shape[1])),np.cumsum(a.astype(np.float64),0)])
    c1,c2,c3=cs(X),cs(X*X),cs(d);n=len(L);t=np.arange(0,n,ST)
    out=[]
    for w in(C,75):
        a=np.maximum(t-w,0);b=np.minimum(t+w+1,n);k=(b-a)[:,None]
        mu=(c1[b]-c1[a])/k;sd=np.sqrt(np.maximum((c2[b]-c2[a])/k-mu*mu,0));de=(c3[b]-c3[a])/k
        out+=[mu,sd,de]
    return np.hstack(out).astype(np.float32)
def target(lab,n):
    t=np.arange(n)*ST*HOP;y=np.zeros(n,np.float32)
    for a,b,s in lab:
        if s:y[(t>=a)&(t<b)]=1
    return y
def first(lab):
    s=[a for a,b,v in lab if v and b-a>.3]
    return s[0] if s else None
S=[]
for sp,src,n,p,L,lab in D:
    X=feats(L);S.append((sp,src,n,X,target(lab,len(X)),first(lab)))
tr=[s for s in S if s[0]=="train"]
X=np.vstack([s[3] for s in tr]);Y=np.concatenate([s[4] for s in tr]);mu,sd=X.mean(0),X.std(0)+1e-3
X=(X-mu)/sd;print(X.shape,Y.mean())
def train(seed,H=48,ep=14,wd=3e-3,drop=.35):
    r=np.random.default_rng(seed);d=X.shape[1]
    P=[r.normal(0,1/np.sqrt(d),(d,H)).astype(np.float32),np.zeros(H,np.float32),r.normal(0,1/np.sqrt(H),H).astype(np.float32),np.float32(0)]
    m=[np.zeros_like(p) for p in P];v=[np.zeros_like(p) for p in P];t=0;N=len(X);bs=256;tot=ep*(N//bs)
    for e in range(ep):
        o=r.permutation(N)
        for i in range(0,N-bs,bs):
            b=o[i:i+bs];x=X[b]+r.normal(0,.15,(bs,d)).astype(np.float32);t+=1
            a=x@P[0]+P[1];h=np.maximum(a,0);k=(r.random(h.shape)>drop)/(1-drop);h=(h*k).astype(np.float32)
            q=1/(1+np.exp(-(h@P[2]+P[3])));g=(q-Y[b])/bs
            gh=np.outer(g,P[2])*k*(a>0)
            G=[x.T@gh,gh.sum(0),h.T@g,g.sum()]
            lr=1.5e-3*(1-t/tot)
            for j in range(4):
                m[j]=.9*m[j]+.1*G[j];v[j]=.999*v[j]+.001*G[j]**2
                P[j]=(P[j]-lr*(m[j]/(1-.9**t)/(np.sqrt(v[j]/(1-.999**t))+1e-8)+(wd*P[j] if j in(0,2) else 0))).astype(np.float32)
    return P
def prob(P,x):
    h=np.maximum(((x-mu)/sd)@P[0]+P[1],0);return 1/(1+np.exp(-(h@P[2]+P[3])))
def onset(p,hi,lo,clear,hold=10):
    # erster Punkt: Mittel der naechsten 2 s > hi und sofort > hi; davor im Mittel unter clear
    n=len(p);c=np.concatenate([[0],np.cumsum(p)])
    for k in range(n-hold):
        if p[k]>hi and (c[k+hold]-c[k])/hold>lo:
            if k*ST*HOP<1.0:return None
            # Unsicher: lange davor schon halb-singend
            a=max(0,k-100);e=max(a,k-4)
            if e>a and (np.sort(p[a:e])[-max(1,(e-a)//10):].mean()>clear):return None
            return k*ST*HOP
    return None
def score(pairs):
    e=[(a,t) for a,t in pairs];sh=[(a,t) for a,t in e if a is not None]
    ok=lambda w:sum(t is not None and abs(a-t)<=w for a,t in sh)
    return dict(n=len(e),shown=len(sh),ok1=ok(1),ok2=ok(2),gross=sum(t is None or abs(a-t)>5 for a,t in sh))
if __name__=="__main__":
    Ps=[train(i) for i in range(3)]
    for sp in("train","valid","test"):
        for src in("jam","ele"):
            q=[s for s in S if s[0]==sp and s[1]==src];pp=np.concatenate([prob(Ps[0],s[3]) for s in q]);y=np.concatenate([s[4] for s in q])
            print(sp,src,"Frames richtig",round(float(((pp>.5)==(y>.5)).mean()),3))
    ens=lambda x:np.mean([prob(P,x) for P in Ps],0)
    V={id(s):ens(s[3]) for s in S}
    best=[]
    for hi in(.5,.6,.7,.8):
        for lo in(.5,.6,.7,.8):
            for cl in(.3,.4,.5,.6,.7,1.1):
                r=score([(onset(V[id(s)],hi,lo,cl),s[5]) for s in S if s[0]=="valid"])
                best.append((r["ok2"]-1.5*(r["shown"]-r["ok2"]),hi,lo,cl,r))
    best.sort(key=lambda a:-a[0])
    for b in best[:6]:print(b)
    _,hi,lo,cl,_=best[0]
    for sp in("valid","test"):
        print("NEU",sp,score([(onset(V[id(s)],hi,lo,cl),s[5]) for s in S if s[0]==sp]),"ohne Sperre",score([(onset(V[id(s)],hi,lo,9),s[5]) for s in S if s[0]==sp]))
    pickle.dump((Ps,mu,sd,hi,lo,cl),open("model.pkl","wb"))
