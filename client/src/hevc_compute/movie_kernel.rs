pub(super) const SOURCE: &str = r#"
// NVENC Main 4:2:0, one independent lossless slice per CTU row.
// Width and visible height come from the bounded diagnostic envelope.
// The SPS must agree before the first CABAC bin can be decoded.
uint wide(){return stream[3];}
uint highY(){return (stream[4]+31)&~31u;}
uint columns(){return wide()/32;}
uint slices(){return highY()/32;}
uint maxBlocks(){return columns()*96;}
// jobs: 40 slots each for slice offsets, counts, status and TU counts,
// then SPS, PPS and error counters. Each CTU can describe 96 4x4 blocks.
[numthreads(128,1,1)]
void movieIndex(uint3 tid:SV_DispatchThreadID){
    baseWord=5;lengthBytes=stream[0];failed=0;
    uint j=tid.x;
    if(j+8>=lengthBytes)return;
    if(octet(j)!=0 || octet(j+1)!=0 || octet(j+2)!=1)return;
    uint typeByte=octet(j+3);
    if(octet(j+4)!=1){InterlockedAdd(jobs[162],1);return;}
    uint a=j+5;
    if(typeByte==38){
        start(a);
        uint first=bitIn();
        bitIn();
        if(ue()!=0){InterlockedAdd(jobs[162],1);return;}
        uint address=0;
        if(first==0)address=take(firstbithigh(columns()*slices()-1)+1);
        uint r=address/columns();
        if(r>=slices() || address!=r*columns() || (r==0)!=(first==1)){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=2){InterlockedAdd(jobs[162],1);return;}
        if(take(2)!=3){InterlockedAdd(jobs[162],1);return;}
        if(se()!=-26){InterlockedAdd(jobs[162],1);return;}
        if(take(2)!=3){InterlockedAdd(jobs[162],1);return;}
        if(take(bitsLeft)!=0 || failed!=0){InterlockedAdd(jobs[162],1);return;}
        InterlockedAdd(jobs[r],int(cursor));
        InterlockedAdd(jobs[40+r],1);
    }else if(typeByte==66){
        // Fixed profile through the coding-tool flags. VUI is not consumed.
        start(a);
        if(take(8)!=1){InterlockedAdd(jobs[162],1);return;}
        take(32);take(32);take(32);
        if(ue()!=0){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=1){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=wide()){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=highY()){InterlockedAdd(jobs[162],1);return;}
        uint crop=0;
        if(bitIn()!=0){
            [loop]for(uint side=0;side<3;side++){
                if(ue()!=0){InterlockedAdd(jobs[162],1);return;}
            }
            crop=2*ue();
        }
        if(crop!=highY()-stream[4]){InterlockedAdd(jobs[162],1);return;}
        if(take(2)!=3){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=4){InterlockedAdd(jobs[162],1);return;}
        bitIn();ue();ue();ue();
        if(take(6)!=18){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=0){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=3){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=3){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=3){InterlockedAdd(jobs[162],1);return;}
        if(take(4)!=6){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=1){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=4){InterlockedAdd(jobs[162],1);return;}
        if(ue()!=0){InterlockedAdd(jobs[162],1);return;}
        if(take(11)!=2000 || failed!=0){InterlockedAdd(jobs[162],1);return;}
        InterlockedAdd(jobs[160],1);
    }else if(typeByte==68){
        start(a);
        if(take(32)!=0xc0adf133u){InterlockedAdd(jobs[162],1);return;}
        if(take(8)!=0x24 || failed!=0){InterlockedAdd(jobs[162],1);return;}
        InterlockedAdd(jobs[161],1);
    }else if(typeByte<64)InterlockedAdd(jobs[162],1);
}

// H.265 section 9.3 context initializers for I slices, in local syntax order.
static const uint initI[132]={
    153,200,139,141,157,154,184,184,63,153,138,138,
    94,138,182,154,154,111,141,154,110,110,124,125,
    140,153,125,127,140,109,111,143,127,111,79,108,
    123,63,110,110,124,125,140,153,125,127,140,109,
    111,143,127,111,79,108,123,63,91,171,134,141,
    111,111,125,110,110,94,124,108,124,107,125,141,
    179,153,125,107,125,141,179,153,125,107,125,141,
    179,153,125,140,139,182,182,152,136,152,136,153,
    136,139,111,136,139,111,140,92,137,138,140,152,
    138,139,153,74,149,92,139,107,122,152,140,179,
    166,182,140,227,122,197,138,153,136,167,152,152
};
groupshared uint states[132];
groupshared uint nzAt[16],magnitudes[16],cg[64];
groupshared uint puMode[16],chromaFlags[5];
static uint rowId,blockCount;
uint ctxBin(uint k){
    uint st=states[k];
    uint flag=decision(st);
    states[k]=st;
    return flag;
}
uint bypassBits(uint n){
    uint value=0;
    [loop]for(uint j=0;j<n;j++)value=(value<<1)|bypass();
    return value;
}
uint lastPos(uint prefix){
    if(prefix<=3)return prefix;
    uint extra=(prefix>>1)-1;
    return ((2+(prefix&1))<<extra)+bypassBits(extra);
}
uint lastPrefix(uint L,bool chroma,uint first){
    uint off=chroma?15:3*(L-2)+((L-1)>>2);
    uint step=chroma?L-2:(L+1)>>2;
    uint p=0;
    [loop]while(p<2*L-1){
        if(ctxBin(first+off+(p>>step))==0)break;
        p++;
    }
    return p;
}
uint scanRank(uint x,uint y,uint n,uint order){
    if(order==1)return y*n+x;
    if(order==2)return x*n+y;
    uint d=x+y;
    if(d<n)return d*(d+1)/2+x;
    d=2*(n-1)-d;
    return n*n-n-d*(d+1)/2+x;
}
static const uint zig[85]={
    0,0,8,1,9,0,8,1,16,9,2,24,17,10,3,25,18,
    11,26,19,27,0,8,1,16,9,2,24,17,10,3,32,25,18,
    11,4,40,33,26,19,12,5,48,41,34,27,20,13,6,56,49,
    42,35,28,21,14,7,57,50,43,36,29,22,15,58,51,44,37,
    30,23,59,52,45,38,31,60,53,46,39,61,54,47,62,55,63
};
uint2 scanCoord(uint rank,uint side,uint order){
    if(order==1)return uint2(rank%side,rank/side);
    if(order==2)return uint2(rank/side,rank%side);
    uint v=zig[(side*side-1)/3+rank];
    return uint2(v&7,v>>3);
}
static const uint sig4[16]={0,1,4,5,2,3,4,5,6,6,8,8,7,7,8,8};
uint sigIndex(uint L,bool chroma,uint order,uint g,uint mask,uint2 p){
    uint off=chroma?27:0;
    if(L==2)return off+sig4[p.x+4*p.y];
    if(g==0 && (p.x|p.y)==0)return off;
    if(chroma)off+=L==3?9:12;
    else off+=(g>0?3:0)+(L==3?(order==0?9:15):21);
    uint sum=p.x+p.y;
    if(mask==0)return off+(sum==0?2:(sum<=2?1:0));
    if(mask==3)return off+2;
    uint coord=mask==1?p.y:p.x;
    return off+(coord<2?2-coord:0);
}
uint sampleOffset(uint x,uint y,uint c){
    return c==0?y*wide()+x:wide()*highY()+(c-1)*(wide()*highY()/4)+y*(wide()/2)+x;
}
// Decode signed residual levels directly into their output slots.
// The reconstruction group consumes each slot before replacing it.
void residual(uint L,uint c,uint mode,uint addr){
    bool chroma=c!=0;
    uint order=0;
    if(L<=(chroma?2:3))order=(mode>=6 && mode<=14)?2:((mode>=22 && mode<=30)?1:0);
    uint x=lastPrefix(L,chroma,20);
    uint y=lastPrefix(L,chroma,38);
    x=lastPos(x);
    y=lastPos(y);
    if(order==2){uint tmp=x;x=y;y=tmp;}
    uint side=1u<<(L-2);
    uint high=scanRank(x>>2,y>>2,side,order);
    uint tail=scanRank(x&3,y&3,4,order);
    uint one=1;
    [loop]for(uint h=0;h<side*side;h++)cg[h]=0;
    [loop]for(int gi=int(high);gi>=0;gi--){
        uint g=uint(gi);
        uint2 groupXY=scanCoord(g,side,order);
        uint k=groupXY.y*side+groupXY.x;
        uint mask=0;
        if(groupXY.x+1<side)mask=cg[k+1];
        if(groupXY.y+1<side)mask+=2*cg[k+side];
        if(g!=0 && g!=high){
            if(ctxBin(56+(chroma?2:0)+uint(mask!=0))==0)continue;
        }
        cg[k]=1;
        uint nz=0;
        [loop]for(int si=(g==high?int(tail):15);si>=0;si--){
            uint2 p=scanCoord(uint(si),4,order);
            bool infer=(g==high && si==int(tail))||(si==0 && g!=0 && g!=high && nz==0);
            if(!infer){if(ctxBin(60+sigIndex(L,chroma,order,g,mask,p))==0)continue;}
            p+=groupXY*4;
            nzAt[nz]=addr+p.x+p.y*(wide()>>uint(chroma));
            magnitudes[nz]=1;
            nz++;
        }
        if(failed!=0)return;
        if(nz==0)continue;
        uint setId=uint(one==0)+((g>0&&!chroma)?2:0);
        uint firstBig=16;
        one=1;
        [loop]for(uint j=0;j<min(8u,nz);j++){
            if(ctxBin(102+(chroma?16:0)+4*setId+one)!=0){
                magnitudes[j]=2;
                firstBig=min(firstBig,j);
                one=0;
            }else if(one!=0)one=min(one+1,3u);
        }
        if(firstBig<8)magnitudes[firstBig]+=ctxBin(126+(chroma?4:0)+setId);
        uint signs=bypassBits(nz);
        uint rice=0;
        [loop]for(uint j=0;j<nz;j++){
            uint value=magnitudes[j];
            if(value==(j>=8?1:(j==firstBig?3:2))){
                value+=uint(remainder(rice));
                if(value>(3u<<rice))rice=min(4u,rice+1);
            }
            if(value>255){failed=91;return;}
            picture[nzAt[j]]=(signs&(1u<<(nz-1-j)))!=0?0u-value:value;
        }
    }
}
// Intra prediction units for one CTU in raster coordinates, 8x8 granularity.
uint intraModes(uint ox,uint oy,uint size,bool nx,uint col){
    uint count=nx?4:1,step=nx?1:size;
    uint flags=0;
    [loop]for(uint j=0;j<count;j++)flags|=ctxBin(7)<<j;
    [loop]for(uint j=0;j<count;j++){
        uint x=ox+(j&1)*step,y=oy+(j>>1)*step;
        uint a=1,b=1;
        // Column three retains the right edge of the previous CTU.
        if(x!=0 || col!=0)a=puMode[y*4+((x+3)&3)];
        if(y!=0)b=puMode[(y-1)*4+x];
        uint m0=a,m1=b,m2=0;
        if(a==b){
            if(a<2){m0=0;m1=1;m2=26;}
            else{m1=2+(a+29)%32;m2=2+(a-1)%32;}
        }else if(a==0 || b==0)m2=(a==1 || b==1)?26:1;
        uint mode=0;
        if((flags&(1u<<j))!=0){
            mode=m0;
            if(bypass()!=0)mode=bypass()!=0?m2:m1;
        }else{
            mode=bypassBits(5);
            uint lo=min(m0,min(m1,m2)),hi=max(m0,max(m1,m2));
            if(mode>=lo)mode++;
            if(mode>=m0+m1+m2-lo-hi)mode++;
            if(mode>=hi)mode++;
        }
        [loop]for(uint dy=0;dy<step;dy++){
            [loop]for(uint dx=0;dx<step;dx++)puMode[(y+dy)*4+x+dx]=mode;
        }
    }
    uint first=puMode[oy*4+ox];
    if(ctxBin(8)==0)return first;
    uint idx=bypassBits(2);
    uint mc=idx==0?0:(idx==1?26:(idx==2?10:1));
    return mc==first?34:mc;
}
uint compactBits(uint v){return (v&1)|((v>>1)&2)|((v>>2)&4);}
static bool deltaSeen;
// Iterative depth-first traversal of the HEVC transform quadtree.
// z counts 4x4 leaves within the coding unit.
void tree(uint ox,uint oy,uint rootL,bool nx,uint chromaMode){
    uint L=rootL,z=0;
    uint total=1u<<(2*(rootL-2));
    [loop]for(uint it=0;it<85 && z<total;it++){
        uint depth=rootL-L;
        bool split=nx && depth==0;
        if(!split && L>2 && depth<3+uint(nx))split=ctxBin(9+5-L)!=0;
        uint bits=3;
        if(depth!=0)bits=chromaFlags[depth-1];
        if(L>2){
            uint child=0;
            [loop]for(uint c=0;c<2;c++){
                if((bits&(1u<<c))!=0)child|=ctxBin(12+depth)<<c;
            }
            bits=child;
        }
        chromaFlags[depth]=bits;
        if(split){L--;continue;}
        uint luma=ctxBin(depth==0?18:17);
        if(!deltaSeen && (bits|luma)!=0){
            if(ctxBin(19)!=0){failed=92;return;}
            deltaSeen=true;
        }
        uint x=ox+4*compactBits(z);
        uint y=oy+4*compactBits(z>>1);
        uint mode=puMode[((y>>3)&3)*4+((x>>3)&3)];
        [loop]for(uint c=0;c<3;c++){
            if(c!=0 && L==2 && (z&3)!=3)break;
            uint scale=c!=0?1:0;
            uint logN=max(2u,L-scale);
            uint sx=((x>>scale)>>logN)<<logN,sy=((y>>scale)>>logN)<<logN;
            uint pred=c==0?mode:chromaMode;
            if(blockCount>=maxBlocks()){failed=93;return;}
            jobs[192+maxBlocks()*rowId+blockCount]=int(sx|(sy<<11)|(pred<<22)|((logN-2)<<28)|(c<<30));
            blockCount++;
            uint coded=c==0?luma:(bits>>(c-1))&1;
            if(coded!=0)residual(logN,c,pred,sampleOffset(sx,sy,c));
            if(failed!=0)return;
        }
        z+=1u<<(2*(L-2));
        if(z<total)L=2+uint(firstbitlow(z))/2;
    }
    if(z!=total)failed=94;
}
uint movieRow(){
    if(jobs[160]!=1 || jobs[161]!=1 || jobs[162]!=0)return 81;
    [loop]for(uint i=0;i<slices();i++){if(jobs[40+i]!=1)return 82;}
    baseWord=5;
    lengthBytes=stream[0];
    if(rowId+1<slices()){
        uint next=uint(jobs[rowId+1]);
        if(next<10+uint(jobs[rowId]))return 83;
        // Stop just before the next start code. Header plus NAL fields
        // consume up to ten bytes, depending on the address width.
        lengthBytes=next-(5+((21+firstbithigh(columns()*slices()-1)+1+7)/8));
    }
    start(uint(jobs[rowId]));
    span=510; offset=take(9);
    if(offset>=span)return 84;
    qp=0;
    [loop]for(uint i=0;i<132;i++)states[i]=initial(int(initI[i]));
    uint leftSplit=0;
    [loop]for(uint col=0;col<columns();col++){
        uint inherit=0;
        if(col!=0)inherit=ctxBin(0);
        if(inherit==0){
            if(ctxBin(1)!=0)return 85;
            if(ctxBin(1)!=0)return 85;
        }
        leftSplit=ctxBin(2+leftSplit);
        deltaSeen=false;
        [loop]for(uint j=0;j<(leftSplit!=0?4:1);j++){
            if(ctxBin(5)==0)return 86;
            bool nx=false;
            if(leftSplit!=0)nx=ctxBin(6)==0;
            uint ox=(j&1)*2,oy=(j>>1)*2;
            uint mc=intraModes(ox,oy,4>>leftSplit,nx,col);
            tree(col*32+ox*8,rowId*32+oy*8,5-leftSplit,nx,mc);
            if(failed!=0)return failed;
        }
        if(endNV()!=(col+1==columns()))return 87;
    }
    return failed;
}
[numthreads(1,1,1)]
void movieEntropy(uint3 tid:SV_DispatchThreadID){
    rowId=tid.x;blockCount=0;failed=0;
    uint code=movieRow();
    jobs[80+rowId]=int(code);
    jobs[120+rowId]=int(blockCount);
}
// The row is an independent slice. Samples from a later transform
// block in Z order are unavailable even if they are in the same row.
uint spread(uint v){return (v&1)|((v&2)<<1)|((v&4)<<2);}
uint zOrder(uint x,uint y,uint c){
    uint scale=uint(c!=0);
    uint bx=x<<scale,by=y<<scale;
    return (bx>>5)*64+spread(bx>>2)+2*spread(by>>2);
}
groupshared int edgeData[129];
groupshared int avgDC;
int neighbor(int k){return edgeData[64+k];}
int refValue(int k,uint n,bool smoothRef){
    int v=neighbor(k);
    if(!smoothRef || abs(k)==int(2*n))return v;
    return (neighbor(k-1)+2*v+neighbor(k+1)+2)>>2;
}
static const int slopes[9]={0,2,5,9,13,17,21,26,32};
static const int inverseSlope[9]={0,4096,1638,910,630,482,390,315,256};
int projection(int k,int axis,int inv){
    return k>=0?axis*k:-axis*((128-k*inv)>>8);
}
int predictSample(uint mode,int i,int j,int n,uint L,uint c){
    if(mode==1){
        int dc=avgDC;
        if(c==0 && n<32){
            if(i==0 && j==0)return (neighbor(-1)+neighbor(1)+2*dc+2)>>2;
            if(i==0)return (neighbor(-j-1)+3*dc+2)>>2;
            if(j==0)return (neighbor(i+1)+3*dc+2)>>2;
        }
        return dc;
    }
    int dist=min(abs(int(mode)-10),abs(int(mode)-26));
    bool filtered=c==0 && n>4 && dist>(n==8?7:(n==16?1:0));
    if(mode==0){
        int h=(n-1-i)*refValue(-1-j,n,filtered)+(1+i)*refValue(n+1,n,filtered);
        int v=(n-1-j)*refValue(1+i,n,filtered)+(1+j)*refValue(-n-1,n,filtered);
        return (h+v+n)>>(L+1);
    }
    bool vert=mode>=18;
    int axis=vert?1:-1;
    int direction=vert?int(mode)-26:10-int(mode);
    int a=abs(direction);
    int u=vert?i:j,v=vert?j:i;
    int delta=(v+1)*slopes[a]*(direction<0?-1:1);
    int k=u+1+(delta>>5),frac=delta&31;
    int p=refValue(projection(k,axis,inverseSlope[a]),n,filtered);
    if(frac!=0){
        int next=refValue(projection(k+1,axis,inverseSlope[a]),n,filtered);
        p=((32-frac)*p+frac*next+16)>>5;
    }
    if(a==0 && c==0 && n<32 && u==0){
        p=clamp(p+((neighbor(-axis*(v+1))-neighbor(0))>>1),0,255);
    }
    return p;
}
[numthreads(64,1,1)]
void moviePredict(uint3 groupId:SV_GroupID,uint lane:SV_GroupIndex){
    uint row=groupId.x;
    uint count=jobs[80+row]==0?min(maxBlocks(),uint(jobs[120+row])):0;
    // FXC cannot prove a UAV count is uniform. Every lane visits
    // the same compile-time number of barriers, even on failed rows.
    [loop]for(uint block=0;block<MOVIE_COLUMNS*96;block++){
        bool validBlock=block<count;
        uint d=uint(jobs[192+maxBlocks()*row+block]);
        uint x=d&2047,y=(d>>11)&2047,mode=(d>>22)&63,L=2+((d>>28)&3),c=d>>30;
        uint n=1u<<L;
        uint rowHeight=c==0?32:16;
        bool top=(y&(rowHeight-1))!=0,left=x!=0;
        uint startZ=zOrder(x,y,c);
        uint availTop=n,availLeft=n;
        if(top && x+n<(wide()>>uint(c!=0)) && zOrder(x+n,y-1,c)<startZ)availTop=2*n;
        if(left && (y&(rowHeight-1))+n<rowHeight && zOrder(x-1,y+n,c)<startZ)availLeft=2*n;
        if(validBlock && lane<2*n){
            int above=128,beside=128;
            if(top)above=int(picture[sampleOffset(x+min(lane,availTop-1),y-1,c)]);
            else if(left)above=int(picture[sampleOffset(x-1,y,c)]);
            if(left)beside=int(picture[sampleOffset(x-1,y+min(lane,availLeft-1),c)]);
            else if(top)beside=int(picture[sampleOffset(x,y-1,c)]);
            edgeData[65+lane]=above;
            edgeData[63-lane]=beside;
            if(lane==0){
                int corner=above;
                if(left && top)corner=int(picture[sampleOffset(x-1,y-1,c)]);
                edgeData[64]=corner;
            }
        }
        GroupMemoryBarrierWithGroupSync();
        if(validBlock && lane==0 && mode==1){
            int sum=int(n);
            [loop]for(uint r=1;r<=n;r++)sum+=edgeData[64+r]+edgeData[64-r];
            avgDC=sum>>(L+1);
        }
        GroupMemoryBarrierWithGroupSync();
        [loop]for(uint t=lane;t<(validBlock?n*n:0);t+=64){
            uint dx=t&(n-1),dy=t>>L;
            uint loc=sampleOffset(x+dx,y+dy,c);
            int sampleYuv=predictSample(mode,int(dx),int(dy),int(n),L,c);
            picture[loc]=uint(clamp(sampleYuv+int(picture[loc]),0,255));
        }
        AllMemoryBarrierWithGroupSync();
    }
}
// Adler-32 with zero seed as used by framecrc. Reduce weighted
// contributions on device. No frame or digest leaves the GPU.
groupshared uint2 sums[128];
[numthreads(128,1,1)]
void movieCheck(uint lane:SV_GroupIndex){
    uint2 sum=0;
    uint ySize=wide()*stream[4];
    uint total=ySize+ySize/2;
    uint pad=wide()*(highY()-stream[4]);
    [loop]for(uint j=lane;j<total;j+=128){
        uint v=picture[j+(j<ySize?0:(j<ySize+ySize/4?pad:pad+pad/4))];
        sum+=uint2(v,((total-j)*v)%65521);
    }
    sums[lane]=sum%65521;
    GroupMemoryBarrierWithGroupSync();
    [unroll]for(uint step=64;step>0;step>>=1){
        if(lane<step)sums[lane]+=sums[lane+step];
        GroupMemoryBarrierWithGroupSync();
    }
    if(lane==0){
        uint2 check=sums[0]%65521;
        uint code=0;
        [loop]for(uint row=0;row<slices();row++)if(jobs[row+80]!=0)code=uint(jobs[row+80]);
        if(code==0 && (check.x|(check.y<<16))!=stream[1])code=95;
        report[stream[2]]=0x80000000u|code;
    }
}
"#;
