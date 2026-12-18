pub(super) const SOURCE: &str = r#"
StructuredBuffer<uint> stream : register(t0);
RWStructuredBuffer<int> jobs : register(u0);
RWStructuredBuffer<uint> picture : register(u1);
static uint baseWord, lengthBytes, cursor, cached, bitsLeft, zeros, failed;
uint octet(uint p) {
    if (p>=lengthBytes) {failed=1;return 0;}
    return (stream[baseWord+(p>>2)] >> (8*(p&3)))&255;
}
uint bitIn(){
    if(bitsLeft==0){
        cached=octet(cursor++);
        if(zeros==2 && cached==3){
            cached=octet(cursor++);
            if(cached>3) failed=1;
            zeros=0;
        }
        zeros=(cached==0)?zeros+1:0;
        bitsLeft=8;
    }
    bitsLeft--;
    return (cached>>bitsLeft)&1;
}
uint take(uint n){
    uint v=0;
    [loop] for(uint j=0;j<n;j++){v=(v<<1)|bitIn();}
    return v;
}
uint ue(){
    uint n=0;
    [loop] while(n<16){if(bitIn()!=0)break;n++;}
    if(n>=16){failed=1;return 0;}
    return (1u<<n)-1+take(n);
}
int se(){
    uint x=ue();
    return (x&1)!=0?int((x+1)>>1):-int(x>>1);
}
void start(uint pos){cursor=pos;bitsLeft=0;zeros=0;}
RWStructuredBuffer<uint> report : register(u2);
static const int scaleQ[6]={40,45,51,57,64,72};
int inverseQ(int level,int q,int depth,int logSize){
    int step=max(0,q+6*(depth-8));
    int shift=depth+logSize-5;
    int scaled=level*scaleQ[step%6]*(16<<(step/6));
    return clamp((scaled+(1<<(shift-1)))>>shift,-32768,32767);
}
"#;
