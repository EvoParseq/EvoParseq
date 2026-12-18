pub(super) const SOURCE: &str = r#"
StructuredBuffer<uint> stream : register(t0);
RWStructuredBuffer<int> jobs : register(u0);
RWStructuredBuffer<uint> picture : register(u1);
RWStructuredBuffer<uint> report : register(u2);
static const int scaleQ[6]={40,45,51,57,64,72};
int inverseQ(int level,int q,int depth,int logSize){
    int step=max(0,q+6*(depth-8));
    int shift=depth+logSize-5;
    int scaled=level*scaleQ[step%6]*(16<<(step/6));
    return clamp((scaled+(1<<(shift-1)))>>shift,-32768,32767);
}
"#;
