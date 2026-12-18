pub(super) const SOURCE: &str = r#"
StructuredBuffer<uint> stream : register(t0);
RWStructuredBuffer<int> jobs : register(u0);
RWBuffer<uint> picture : register(u1);
RWStructuredBuffer<uint> report : register(u2);
// QP 0..29, validated per slice by the Main 8-bit entropy reader.
// Fold the six base gains and power of two into a single exact multiplier.
static const int inverseGain[30]={640,720,816,912,1024,1152,1280,1440,1632,1824,2048,2304,2560,2880,3264,3648,4096,4608,5120,5760,6528,7296,8192,9216,10240,11520,13056,14592,16384,18432};
int inverseQ(int level,int gain,int logSize){
    int shift=3+logSize;
    return clamp((level*gain+(1<<(shift-1)))>>shift,-32768,32767);
}
"#;
