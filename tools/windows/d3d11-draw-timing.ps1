# SPDX-License-Identifier: MIT
# Per-draw cost probe, after d3d11-depth-timing.ps1; normal public D3D11 only.
# A frame is N small indexed draws, each with its own vertices and indices and a constant-buffer
# update before it. -Buffers dynamic: vertex and index buffer are mapped (WRITE_DISCARD) and
# rewritten every frame, the constant buffer is mapped (WRITE_DISCARD) before every draw.
# -Buffers static: immutable vertex and index buffer, the constant buffer updated with
# UpdateSubresource. GPU time is the timestamp delta around the draws; the image is checked in
# full every frame (every draw's cell, its colour from the vertex data, the constant buffer and
# the frame), pipeline statistics in a separate untimed pass. Prints the medians per N and the
# least-squares slope in us per draw.
[CmdletBinding()]
param(
  [ValidateSet('static','dynamic','both')][string]$Buffers='both',
  [string]$Draws='0,250,500,1000',
  [ValidateSet('1','4','16','64')][int]$Quads=16,
  [switch]$Shared,
  [ValidateRange(1,20)][int]$Samples=8,
  [ValidateRange(1,5)][int]$Warmup=2,
  [ValidateRange(1,30)][int]$TimeoutSeconds=10,
  [switch]$CompileOnly
)
$ErrorActionPreference='Stop'
$src = @'
using System; using System.Runtime.InteropServices; using System.Collections.Generic;
[ComImport, Guid("770aae78-f26f-4dba-a829-253c83d1b387"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IDXGIFactory1 {
  void SetPrivateData(); void SetPrivateDataInterface(); void GetPrivateData(); void GetParent();
  void EnumAdapters(); void MakeWindowAssociation(); void GetWindowAssociation(); void CreateSwapChain(); void CreateSoftwareAdapter();
  [PreserveSig] int EnumAdapters1(uint i, [MarshalAs(UnmanagedType.IUnknown)] out object a);
}
[StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
public struct DESC1 { [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string Description; public uint VendorId, DeviceId, SubSysId, Revision; public IntPtr Ded, DedSys, Shared; public uint LuidLo; public int LuidHi; public uint Flags; }
[ComImport, Guid("29038f61-3839-4626-91fd-086879011a05"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IDXGIAdapter1 {
  void SetPrivateData(); void SetPrivateDataInterface(); void GetPrivateData(); void GetParent();
  void EnumOutputs(); void GetDesc(); void CheckInterfaceSupport();
  [PreserveSig] int GetDesc1(out DESC1 d);
}
public static class DrawProbe {
  public static bool Passed = false;
  public const int Size=1024,Cell=32,Inner=16,Margin=8;   // 32 x 32 cells of 32 px, a 16 px square in each
  public static int Quads=16,Samples=8,Warmup=2,TimeoutSeconds=10;
  public static bool Shared=false;   // every draw fetches draw 0's vertices and indices again
  public static int[] Draws=new int[]{0,250,500,1000};
  public static string[] Arms=new string[]{"static","dynamic"};
  static readonly System.Diagnostics.Stopwatch Clock = System.Diagnostics.Stopwatch.StartNew();
  public static void Stage(string name) { Console.WriteLine("stage " + Clock.ElapsedMilliseconds + " ms: " + name); Console.Out.Flush(); }
  [DllImport("dxgi.dll")] static extern int CreateDXGIFactory1(ref Guid riid, [MarshalAs(UnmanagedType.IUnknown)] out object f);
  [DllImport("d3d11.dll")] static extern int D3D11CreateDevice(IntPtr adapter, int type, IntPtr sw, uint flags, IntPtr fl, uint nfl, uint sdk, out IntPtr dev, out int level, out IntPtr ctx);
  public static string Run() {
    var s = new System.Text.StringBuilder(); Guid g = typeof(IDXGIFactory1).GUID; object fo;
    int hr = CreateDXGIFactory1(ref g, out fo); if (hr != 0) return "CreateDXGIFactory1 " + hr.ToString("x");
    var f = (IDXGIFactory1)fo;
    for (uint i = 0; ; i++) {
      object ao; if (f.EnumAdapters1(i, out ao) != 0) break;
      var a = (IDXGIAdapter1)ao; DESC1 d; a.GetDesc1(out d);
      s.AppendLine(String.Format("adapter {0}: {1} ven {2:x4} dev {3:x4} dedicated {4} MiB flags {5}", i, d.Description, d.VendorId, d.DeviceId, d.Ded.ToInt64() >> 20, d.Flags));
      if (d.VendorId != 0x10de || d.DeviceId != 0x1f02 || (d.Flags & 2) != 0) { Marshal.ReleaseComObject(ao); continue; }
      IntPtr pa = Marshal.GetComInterfaceForObject(a, typeof(IDXGIAdapter1)); IntPtr dev, ctx; int lvl;
      Stage("D3D11CreateDevice begin: " + d.Description);
      hr = D3D11CreateDevice(pa, 0, IntPtr.Zero, 0, IntPtr.Zero, 0, 7, out dev, out lvl, out ctx);
      Stage("D3D11CreateDevice end: 0x" + hr.ToString("x8"));
      try { if (hr == 0) { foreach (string arm in Arms) s.AppendLine(DrawGate.Run(dev, ctx, arm == "dynamic")); Passed = true; } }
      finally { if (ctx != IntPtr.Zero) Marshal.Release(ctx); if (dev != IntPtr.Zero) Marshal.Release(dev); Marshal.Release(pa); Marshal.ReleaseComObject(ao); }
      if (Passed) break;
    }
    Marshal.ReleaseComObject(fo);
    return s.ToString();
  }
}

public static class DrawGate {
  // ID3D11Device/ID3D11DeviceContext ABI, including inherited IUnknown/DeviceChild slots.
  [StructLayout(LayoutKind.Sequential)] struct Texture { public uint W,H,Mips,Array,Format,Samples,Quality,Usage,Bind,CPU,Misc; }
  [StructLayout(LayoutKind.Sequential)] struct BufferDesc { public uint Bytes,Usage,Bind,CPU,Misc,Stride; }
  [StructLayout(LayoutKind.Sequential)] struct InitData { public IntPtr Data; public uint Pitch,SlicePitch; }
  [StructLayout(LayoutKind.Sequential)] struct Element { public IntPtr Name; public uint Index,Format,Slot,Offset,Class,Step; }
  [StructLayout(LayoutKind.Sequential)] struct RasterDesc { public uint Fill,Cull; public int FrontCCW,Bias; public float BiasClamp,Slope; public int DepthClip,Scissor,Multisample,Lines; }
  [StructLayout(LayoutKind.Sequential)] struct Viewport { public float X,Y,W,H,Min,Max; }
  [StructLayout(LayoutKind.Sequential)] struct QueryDesc { public uint Query,Misc; }
  [StructLayout(LayoutKind.Sequential)] struct Disjoint { public ulong Frequency; public int Invalid; }
  [StructLayout(LayoutKind.Sequential)] struct PipelineStats {
    public ulong IAVertices,IAPrimitives,VSInvocations,GSInvocations,GSPrimitives;
    public ulong CInvocations,CPrimitives,PSInvocations,HSInvocations,DSInvocations,CSInvocations;
  }
  [StructLayout(LayoutKind.Sequential)] struct Mapped { public IntPtr Data; public uint Row,Depth; }
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int CreateBuffer(IntPtr self,ref BufferDesc desc,IntPtr init,out IntPtr buffer);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int CreateTexture(IntPtr self, ref Texture desc, IntPtr data, out IntPtr texture);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int CreateView(IntPtr self, IntPtr resource, IntPtr desc, out IntPtr view);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int CreateLayout(IntPtr self,[In] Element[] elements,uint n,IntPtr code,UIntPtr size,out IntPtr layout);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int CreateShader(IntPtr self, IntPtr bytes, UIntPtr size, IntPtr linkage, out IntPtr shader);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int CreateRaster(IntPtr self,ref RasterDesc desc,out IntPtr state);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int CreateQuery(IntPtr self,ref QueryDesc desc,out IntPtr query);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate IntPtr BlobPtr(IntPtr self);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate UIntPtr BlobSize(IntPtr self);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void SetBuffers(IntPtr self,uint start,uint n,ref IntPtr buffer);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void SetShader(IntPtr self,IntPtr shader,IntPtr instances,uint n);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void DrawIndexed(IntPtr self,uint indices,uint firstIndex,int baseVertex);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int Map(IntPtr self,IntPtr resource,uint sub,uint mode,uint flags,out Mapped mapped);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void Unmap(IntPtr self,IntPtr resource,uint sub);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void SetObject(IntPtr self,IntPtr value);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void SetVertexBuffers(IntPtr self,uint start,uint n,ref IntPtr buffer,ref uint stride,ref uint offset);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void SetIndexBuffer(IntPtr self,IntPtr buffer,uint format,uint offset);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void Topology(IntPtr self,uint value);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void QueryCommand(IntPtr self,IntPtr query);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int GetData(IntPtr self,IntPtr query,IntPtr data,uint size,uint flags);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void Targets(IntPtr self,uint n,ref IntPtr view,IntPtr depth);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void SetViewport(IntPtr self,uint n,ref Viewport viewport);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void Copy(IntPtr self,IntPtr dst,IntPtr src);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void Update(IntPtr self,IntPtr resource,uint sub,IntPtr box,IntPtr data,uint rowPitch,uint depthPitch);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void Clear(IntPtr self,IntPtr view,[In] float[] color);
  [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void Flush(IntPtr self);
  [DllImport("d3dcompiler_47.dll",CharSet=CharSet.Ansi,ExactSpelling=true)]
  static extern int D3DCompile(byte[] src,UIntPtr size,string name,IntPtr defs,IntPtr include,string entry,string target,uint flags,uint flags2,out IntPtr code,out IntPtr errors);
  static T Fn<T>(IntPtr obj,int slot) { return (T)(object)Marshal.GetDelegateForFunctionPointer(Marshal.ReadIntPtr(Marshal.ReadIntPtr(obj),slot*IntPtr.Size),typeof(T)); }
  static void Check(int hr,string op) { if(hr<0) throw new Exception(op+" HRESULT 0x"+hr.ToString("x8")); }
  const int Stride=12,CbBytes=32;
  // The constant buffer gives the cell's origin in pixels, 2/size and a tint; the vertex its
  // position inside the cell in pixels and a colour. The pixel is (vertex red, tint green, tint blue).
  const string Hlsl="cbuffer C:register(b0) { float2 origin; float2 inv; float4 tint; }; "+
    "struct I { float2 p:POSITION; float4 c:COLOR0; }; struct O { float4 p:SV_Position; nointerpolation float4 c:COLOR0; }; "+
    "O vs(I i) { O o; float2 q=(origin+i.p)*inv; o.p=float4(q.x-1.0,1.0-q.y,0.5,1); o.c=float4(i.c.r,tint.g,tint.b,1); return o; } "+
    "float4 ps(O i):SV_Target { return i.c; }";
  static IntPtr Compile(string entry,string target) {
    byte[] src=System.Text.Encoding.ASCII.GetBytes(Hlsl);IntPtr code=IntPtr.Zero,errors=IntPtr.Zero;
    try {
      int hr=D3DCompile(src,(UIntPtr)src.Length,"caraxes-draw",IntPtr.Zero,IntPtr.Zero,entry,target,0,0,out code,out errors);
      if(hr<0 && errors!=IntPtr.Zero) throw new Exception(Marshal.PtrToStringAnsi(Fn<BlobPtr>(errors,3)(errors)));
      Check(hr,"D3DCompile");
      return code;
    } finally { if(errors!=IntPtr.Zero)Marshal.Release(errors); }
  }
  static void Deadline(System.Diagnostics.Stopwatch clock) {
    if(clock.Elapsed.TotalSeconds>=DrawProbe.TimeoutSeconds)
      throw new TimeoutException("query/map completion deadline exceeded");
  }
  static void PollPause() { System.Threading.Thread.SpinWait(64); System.Threading.Thread.Yield(); }
  // Per draw: Quads quads tiling the inner square, four vertices and six indices each.
  public static int VerticesPerDraw { get { return 4*DrawProbe.Quads; } }
  public static int IndicesPerDraw { get { return 6*DrawProbe.Quads; } }
  public static byte VertexRed(bool dynamic,int frame) { return dynamic?(byte)((frame&1)!=0?191:64):(byte)128; }
  public static byte TintGreen(int draw) { return (byte)(32+64*(draw%4)); }
  public static byte TintBlue(int frame) { return (byte)((frame&1)!=0?191:64); }
  // Vertex and index data of draws [0, draws): every draw has its own, at its own offset.
  public static void Fill(IntPtr vertices,IntPtr indices,int draws,byte red) {
    int k=(int)Math.Round(Math.Sqrt(DrawProbe.Quads));float step=(float)DrawProbe.Inner/k;
    byte[] v=new byte[draws*VerticesPerDraw*Stride];short[] ix=new short[draws*IndicesPerDraw];
    int at=0,ia=0;
    for(int d=0;d<draws;d++) for(int q=0;q<DrawProbe.Quads;q++) {
      float x0=DrawProbe.Margin+(q%k)*step,y0=DrawProbe.Margin+(q/k)*step;
      for(int c=0;c<4;c++) {
        Buffer.BlockCopy(BitConverter.GetBytes(x0+((c&1)!=0?step:0)),0,v,at,4);
        Buffer.BlockCopy(BitConverter.GetBytes(y0+((c&2)!=0?step:0)),0,v,at+4,4);
        v[at+8]=red;v[at+9]=0;v[at+10]=0;v[at+11]=255;at+=Stride;
      }
      int b=4*q; // top-left, top-right, bottom-left, bottom-right: two clockwise triangles
      ix[ia++]=(short)b;ix[ia++]=(short)(b+1);ix[ia++]=(short)(b+2);
      ix[ia++]=(short)(b+1);ix[ia++]=(short)(b+3);ix[ia++]=(short)(b+2);
    }
    if(draws>0) { Marshal.Copy(v,0,vertices,v.Length);Marshal.Copy(ix,0,indices,ix.Length); }
  }
  static bool Near(byte[] row,int at,int r,int g,int b) {
    return Math.Abs(row[at]-r)<=1 && Math.Abs(row[at+1]-g)<=1 && Math.Abs(row[at+2]-b)<=1 && row[at+3]==255;
  }
  // The whole image: draw d's square in cell d with its colour, black everywhere else.
  static double Readback(IntPtr ctx,IntPtr staging,int draws,bool dynamic,int frame,
                         System.Diagnostics.Stopwatch completion,out uint mapCalls) {
    mapCalls=0;int size=DrawProbe.Size,per=size/DrawProbe.Cell;
    Map map=Fn<Map>(ctx,14);Unmap unmap=Fn<Unmap>(ctx,15);Mapped m;
    var mapClock=System.Diagnostics.Stopwatch.StartNew();
    for(;;) {
      Deadline(completion);mapCalls++;
      int hr=map(ctx,staging,0,1,0x100000,out m); // READ + DO_NOT_WAIT
      if(hr==unchecked((int)0x887A000A)) { PollPause();continue; }
      Check(hr,"Map(readback, DO_NOT_WAIT)");break;
    }
    double mapWaitMs=mapClock.Elapsed.TotalMilliseconds;
    try {
      if(m.Data==IntPtr.Zero || m.Row<(uint)size*4)throw new Exception("invalid mapped texture");
      byte[] row=new byte[size*4];int red=VertexRed(dynamic,frame),blue=TintBlue(frame);
      for(int y=0;y<size;y++) {
        Marshal.Copy(IntPtr.Add(m.Data,checked((int)m.Row*y)),row,0,row.Length);
        int cy=y/DrawProbe.Cell,ly=y%DrawProbe.Cell;
        for(int x=0;x<size;x++) {
          int d=cy*per+x/DrawProbe.Cell,lx=x%DrawProbe.Cell;
          bool inside=d<draws && lx>=DrawProbe.Margin && lx<DrawProbe.Margin+DrawProbe.Inner &&
                      ly>=DrawProbe.Margin && ly<DrawProbe.Margin+DrawProbe.Inner;
          if(inside ? !Near(row,x*4,red,TintGreen(d),blue) : !Near(row,x*4,0,0,0))
            throw new Exception("image mismatch at "+x+","+y+" (draw "+d+", frame "+frame+"): got "+
              row[x*4]+","+row[x*4+1]+","+row[x*4+2]+","+row[x*4+3]+(inside?" inside":" outside"));
        }
      }
    } finally { unmap(ctx,staging,0); }
    Deadline(completion);
    return mapWaitMs;
  }
  static void ReadQuery(IntPtr ctx,IntPtr query,IntPtr output,uint bytes,System.Diagnostics.Stopwatch completion) {
    GetData get=Fn<GetData>(ctx,29);
    for(;;) {
      Deadline(completion);
      int hr=get(ctx,query,output,bytes,1); // DONOTFLUSH
      if(hr==0)return;
      Check(hr,"GetData");
      if(hr!=1)throw new Exception("GetData returned unexpected status "+hr);
      PollPause();
    }
  }
  static double GpuMs(ulong start,ulong end,Disjoint data,bool mayBeZero) {
    if(data.Invalid!=0 || data.Frequency==0 || end<start || (end==start && !mayBeZero))
      throw new Exception("UNUSABLE: disjoint/zero-frequency/zero-or-unordered timestamp delta");
    return (end-start)*1000.0/data.Frequency;
  }
  public static double Median(List<double> v) {
    var s=new List<double>(v);s.Sort();int n=s.Count;
    return n==0?0:(n%2!=0?s[n/2]:(s[n/2-1]+s[n/2])/2);
  }
  // Least-squares slope of y over x.
  public static double Slope(double[] x,double[] y) {
    double mx=0,my=0;for(int i=0;i<x.Length;i++) { mx+=x[i];my+=y[i]; }
    mx/=x.Length;my/=x.Length;double num=0,den=0;
    for(int i=0;i<x.Length;i++) { num+=(x[i]-mx)*(y[i]-my);den+=(x[i]-mx)*(x[i]-mx); }
    return den==0?0:num/den;
  }
  public static string SelfTest() {
    if(Marshal.SizeOf(typeof(BufferDesc))!=24 || Marshal.SizeOf(typeof(Element))!=8+IntPtr.Size+16 ||
       Marshal.SizeOf(typeof(RasterDesc))!=40 || Marshal.SizeOf(typeof(InitData))!=IntPtr.Size+8 ||
       Marshal.SizeOf(typeof(QueryDesc))!=8 || Marshal.SizeOf(typeof(Disjoint))!=16 || Marshal.SizeOf(typeof(PipelineStats))!=88)
      throw new Exception("ABI struct layout mismatch");
    if(Math.Abs(GpuMs(10,30,new Disjoint{Frequency=10000},false)-2)>0.000001 || GpuMs(5,5,new Disjoint{Frequency=1},true)!=0)
      throw new Exception("timestamp conversion mismatch");
    int rejected=0;
    try { GpuMs(1,1,new Disjoint{Frequency=1},false); } catch { rejected++; }
    try { GpuMs(2,1,new Disjoint{Frequency=1},true); } catch { rejected++; }
    try { GpuMs(1,2,new Disjoint{Frequency=1,Invalid=1},true); } catch { rejected++; }
    if(rejected!=3)throw new Exception("invalid timing not rejected");
    if(Math.Abs(Slope(new double[]{0,250,500,1000},new double[]{5,2505,5005,10005})-10)>0.000001)
      throw new Exception("slope mismatch");
    if(Median(new List<double>{3,1,2})!=2 || Median(new List<double>{4,1,2,3})!=2.5)throw new Exception("median mismatch");
    int previous=DrawProbe.Quads;DrawProbe.Quads=4;
    IntPtr v=Marshal.AllocHGlobal(2*16*Stride),ix=Marshal.AllocHGlobal(2*24*2);
    try {
      Fill(v,ix,2,77);
      // Draw 1, quad 3 (the lower right of 2 x 2), its bottom-right vertex: (8+16, 8+16), red 77.
      int at=(16+3*4+3)*Stride;
      if(Marshal.ReadInt32(v,at)!=BitConverter.ToInt32(BitConverter.GetBytes(24f),0) ||
         Marshal.ReadInt32(v,at+4)!=BitConverter.ToInt32(BitConverter.GetBytes(24f),0) || Marshal.ReadByte(v,at+8)!=77 ||
         Marshal.ReadInt16(ix,(24+3*6+4)*2)!=15)
        throw new Exception("vertex/index fill mismatch");
    } finally { Marshal.FreeHGlobal(v);Marshal.FreeHGlobal(ix);DrawProbe.Quads=previous; }
    if(VertexRed(true,0)==VertexRed(true,1) || TintBlue(0)==TintBlue(1) || TintGreen(0)==TintGreen(1))
      throw new Exception("frame/draw colours do not differ");
    return "CompileOnly self-test PASS: buffer/layout/query ABI + timing rejection + slope/median + fill; no GPU calls";
  }
  public static string Run(IntPtr dev,IntPtr ctx,bool dynamic) {
    IntPtr render=IntPtr.Zero,staging=IntPtr.Zero,rtv=IntPtr.Zero,vs=IntPtr.Zero,ps=IntPtr.Zero,layout=IntPtr.Zero,raster=IntPtr.Zero;
    IntPtr vb=IntPtr.Zero,ib=IntPtr.Zero,cb=IntPtr.Zero,vsCode=IntPtr.Zero,psCode=IntPtr.Zero;
    IntPtr disjoint=IntPtr.Zero,start=IntPtr.Zero,end=IntPtr.Zero,statistics=IntPtr.Zero,data=IntPtr.Zero;
    IntPtr vertices=IntPtr.Zero,verticesOdd=IntPtr.Zero,indices=IntPtr.Zero,constants=IntPtr.Zero,position=IntPtr.Zero,color=IntPtr.Zero;
    int size=DrawProbe.Size,per=size/DrawProbe.Cell,maxDraws=0;string arm=dynamic?"dynamic":"static";
    foreach(int n in DrawProbe.Draws)maxDraws=Math.Max(maxDraws,n);
    if(maxDraws<1 || maxDraws>per*per)throw new Exception("draw counts must reach 1.."+(per*per));
    try {
      DrawProbe.Stage(arm+" resources begin");
      Texture t=new Texture { W=(uint)size,H=(uint)size,Mips=1,Array=1,Format=28,Samples=1,Bind=0x20 };
      Check(Fn<CreateTexture>(dev,5)(dev,ref t,IntPtr.Zero,out render),"CreateTexture2D(render)");
      t.Usage=3;t.Bind=0;t.CPU=0x20000;
      Check(Fn<CreateTexture>(dev,5)(dev,ref t,IntPtr.Zero,out staging),"CreateTexture2D(staging)");
      Check(Fn<CreateView>(dev,9)(dev,render,IntPtr.Zero,out rtv),"CreateRenderTargetView");
      vsCode=Compile("vs","vs_4_0");psCode=Compile("ps","ps_4_0");
      IntPtr vsBytes=Fn<BlobPtr>(vsCode,3)(vsCode);UIntPtr vsSize=Fn<BlobSize>(vsCode,4)(vsCode);
      Check(Fn<CreateShader>(dev,12)(dev,vsBytes,vsSize,IntPtr.Zero,out vs),"CreateVertexShader");
      Check(Fn<CreateShader>(dev,15)(dev,Fn<BlobPtr>(psCode,3)(psCode),Fn<BlobSize>(psCode,4)(psCode),IntPtr.Zero,out ps),"CreatePixelShader");
      position=Marshal.StringToHGlobalAnsi("POSITION");color=Marshal.StringToHGlobalAnsi("COLOR");
      Element[] elements={ new Element{Name=position,Format=16,Offset=0},new Element{Name=color,Format=28,Offset=8} };
      Check(Fn<CreateLayout>(dev,11)(dev,elements,2,vsBytes,vsSize,out layout),"CreateInputLayout");
      RasterDesc rd=new RasterDesc{Fill=3,Cull=1,DepthClip=1};
      Check(Fn<CreateRaster>(dev,22)(dev,ref rd,out raster),"CreateRasterizerState");
      // Buffers: immutable with their data, or dynamic and rewritten every frame.
      int vbBytes=maxDraws*VerticesPerDraw*Stride,ibBytes=maxDraws*IndicesPerDraw*2;
      // The data of even and of odd frames, made once: a frame's rewrite is two Maps and copies.
      vertices=Marshal.AllocHGlobal(vbBytes);verticesOdd=Marshal.AllocHGlobal(vbBytes);
      indices=Marshal.AllocHGlobal(ibBytes);constants=Marshal.AllocHGlobal(CbBytes);
      Fill(verticesOdd,indices,maxDraws,VertexRed(dynamic,1));Fill(vertices,indices,maxDraws,VertexRed(dynamic,0));
      CreateBuffer createBuffer=Fn<CreateBuffer>(dev,3);
      BufferDesc bd=new BufferDesc{Bytes=(uint)vbBytes,Usage=dynamic?2u:1u,Bind=1,CPU=dynamic?0x10000u:0u};
      InitData init=new InitData{Data=vertices};IntPtr initPtr=Marshal.AllocHGlobal(Marshal.SizeOf(typeof(InitData)));
      try {
        Marshal.StructureToPtr(init,initPtr,false);
        Check(createBuffer(dev,ref bd,initPtr,out vb),"CreateBuffer(vertex)");
        bd.Bytes=(uint)ibBytes;bd.Bind=2;init.Data=indices;Marshal.StructureToPtr(init,initPtr,false);
        Check(createBuffer(dev,ref bd,initPtr,out ib),"CreateBuffer(index)");
      } finally { Marshal.FreeHGlobal(initPtr); }
      bd=new BufferDesc{Bytes=CbBytes,Usage=dynamic?2u:0u,Bind=4,CPU=dynamic?0x10000u:0u};
      Check(createBuffer(dev,ref bd,IntPtr.Zero,out cb),"CreateBuffer(constant)");
      QueryDesc q=new QueryDesc{Query=3};CreateQuery create=Fn<CreateQuery>(dev,24);
      Check(create(dev,ref q,out disjoint),"CreateQuery(DISJOINT)");
      q.Query=2;Check(create(dev,ref q,out start),"CreateQuery(start)");Check(create(dev,ref q,out end),"CreateQuery(end)");
      q.Query=4;int statsHr=create(dev,ref q,out statistics);
      if(statsHr!=0) {
        if(statistics!=IntPtr.Zero) { Marshal.Release(statistics);statistics=IntPtr.Zero; }
        Console.WriteLine("statistics: UNSUPPORTED HRESULT 0x"+statsHr.ToString("x8"));
      }
      data=Marshal.AllocHGlobal(88);
      Fn<Targets>(ctx,33)(ctx,1,ref rtv,IntPtr.Zero);
      Fn<SetShader>(ctx,11)(ctx,vs,IntPtr.Zero,0);Fn<SetShader>(ctx,9)(ctx,ps,IntPtr.Zero,0);
      Fn<SetObject>(ctx,17)(ctx,layout);Fn<SetObject>(ctx,43)(ctx,raster);Fn<Topology>(ctx,24)(ctx,4);
      uint stride=Stride,offset=0;Fn<SetVertexBuffers>(ctx,18)(ctx,0,1,ref vb,ref stride,ref offset);
      Fn<SetIndexBuffer>(ctx,19)(ctx,ib,57,0);Fn<SetBuffers>(ctx,7)(ctx,0,1,ref cb);
      Viewport vp=new Viewport { W=size,H=size,Max=1 };Fn<SetViewport>(ctx,44)(ctx,1,ref vp);
      DrawIndexed draw=Fn<DrawIndexed>(ctx,12);Clear clear=Fn<Clear>(ctx,50);Copy copy=Fn<Copy>(ctx,47);Flush flush=Fn<Flush>(ctx,111);
      Map map=Fn<Map>(ctx,14);Unmap unmap=Fn<Unmap>(ctx,15);Update update=Fn<Update>(ctx,48);
      QueryCommand beginQuery=Fn<QueryCommand>(ctx,27),endQuery=Fn<QueryCommand>(ctx,28);
      float[] black={0,0,0,1};float[] cbData=new float[8];
      // One frame's draws: [dynamic: rewrite the vertex and index buffer], then per draw the
      // constant buffer and one DrawIndexed of the draw's own vertices and indices.
      Action<int,int> rewrite=delegate(int draws,int frame) {
        if(!dynamic || draws==0)return;
        Mapped m;
        Check(map(ctx,vb,0,4,0,out m),"Map(vertex, WRITE_DISCARD)");
        try { CopyMemory(m.Data,(frame&1)!=0?verticesOdd:vertices,(UIntPtr)(uint)(draws*VerticesPerDraw*Stride)); } finally { unmap(ctx,vb,0); }
        Check(map(ctx,ib,0,4,0,out m),"Map(index, WRITE_DISCARD)");
        try { CopyMemory(m.Data,indices,(UIntPtr)(uint)(draws*IndicesPerDraw*2)); } finally { unmap(ctx,ib,0); }
      };
      Action<int,int> issue=delegate(int draws,int frame) {
        cbData[2]=2.0f/size;cbData[3]=2.0f/size;cbData[4]=0;cbData[7]=1;cbData[6]=TintBlue(frame)/255.0f;
        for(int d=0;d<draws;d++) {
          cbData[0]=(d%per)*DrawProbe.Cell;cbData[1]=(d/per)*DrawProbe.Cell;cbData[5]=TintGreen(d)/255.0f;
          if(dynamic) {
            Mapped m;Check(map(ctx,cb,0,4,0,out m),"Map(constant, WRITE_DISCARD)");
            Marshal.Copy(cbData,0,m.Data,8);unmap(ctx,cb,0);
          } else {
            Marshal.Copy(cbData,0,constants,8);update(ctx,cb,0,IntPtr.Zero,constants,0,0);
          }
          int from=DrawProbe.Shared?0:d;
          draw(ctx,(uint)IndicesPerDraw,(uint)(from*IndicesPerDraw),from*VerticesPerDraw);
        }
      };
      if(statistics!=IntPtr.Zero) {
        // Separate untimed pass: statistics query overhead is never a GPU-timing sample.
        var completion=System.Diagnostics.Stopwatch.StartNew();uint mapCalls;
        clear(ctx,rtv,black);rewrite(maxDraws,1);
        beginQuery(ctx,statistics);issue(maxDraws,1);endQuery(ctx,statistics);
        copy(ctx,staging,render);flush(ctx);
        Readback(ctx,staging,maxDraws,dynamic,1,completion,out mapCalls);
        ReadQuery(ctx,statistics,data,88,completion);
        PipelineStats stats=(PipelineStats)Marshal.PtrToStructure(data,typeof(PipelineStats));
        if(stats.IAVertices!=(ulong)maxDraws*(ulong)IndicesPerDraw || stats.IAPrimitives!=(ulong)maxDraws*2UL*(ulong)DrawProbe.Quads ||
           stats.VSInvocations==0 || stats.PSInvocations<(ulong)maxDraws*(ulong)(DrawProbe.Inner*DrawProbe.Inner))
          throw new Exception("pipeline statistics mismatch: IAVertices="+stats.IAVertices+" IAPrimitives="+stats.IAPrimitives+
            " VSInvocations="+stats.VSInvocations+" PSInvocations="+stats.PSInvocations);
        Console.WriteLine("statistics arm={0} draws={1}: IAVertices={2} IAPrimitives={3} VSInvocations={4} PSInvocations={5}: PASS",
          arm,maxDraws,stats.IAVertices,stats.IAPrimitives,stats.VSInvocations,stats.PSInvocations);
      }
      Console.WriteLine("batch arm={0} size={1} quads_per_draw={2} vertices_per_draw={3} indices_per_draw={4} data={5} warmup={6} samples={7}",
        arm,size,DrawProbe.Quads,VerticesPerDraw,IndicesPerDraw,DrawProbe.Shared?"shared":"own",DrawProbe.Warmup,DrawProbe.Samples);
      Console.WriteLine("phase,arm,draws,index,cpu_rewrite_ms,cpu_issue_ms,cpu_flush_ms,cpu_map_wait_ms,cpu_wall_ms,gpu_draw_ms,frequency_hz");
      var xs=new List<double>();var gpuMed=new List<double>();var wallMed=new List<double>();var issueMed=new List<double>();
      int frameNo=0;
      foreach(int draws in DrawProbe.Draws) {
        var gpu=new List<double>();var wall=new List<double>();var issued=new List<double>();
        for(int i=0;i<DrawProbe.Warmup+DrawProbe.Samples;i++,frameNo++) {
          var wallClock=System.Diagnostics.Stopwatch.StartNew();
          clear(ctx,rtv,black);
          var rewriteClock=System.Diagnostics.Stopwatch.StartNew();rewrite(draws,frameNo);rewriteClock.Stop();
          var issueClock=System.Diagnostics.Stopwatch.StartNew();
          beginQuery(ctx,disjoint);endQuery(ctx,start);
          issue(draws,frameNo);
          endQuery(ctx,end);endQuery(ctx,disjoint);issueClock.Stop();
          copy(ctx,staging,render);
          var flushClock=System.Diagnostics.Stopwatch.StartNew();flush(ctx);flushClock.Stop();
          var completion=System.Diagnostics.Stopwatch.StartNew();uint mapCalls;
          double issuedMs=wallClock.Elapsed.TotalMilliseconds; // up to the flush; then the wait for the image
          double mapMs=Readback(ctx,staging,draws,dynamic,frameNo,completion,out mapCalls);
          double wallMs=issuedMs+mapMs;
          ReadQuery(ctx,disjoint,data,16,completion);
          Disjoint timing=(Disjoint)Marshal.PtrToStructure(data,typeof(Disjoint));
          ReadQuery(ctx,start,data,8,completion);ulong first=unchecked((ulong)Marshal.ReadInt64(data));
          ReadQuery(ctx,end,data,8,completion);ulong last=unchecked((ulong)Marshal.ReadInt64(data));
          double gpuMs=GpuMs(first,last,timing,draws==0);bool sample=i>=DrawProbe.Warmup;
          if(sample) { gpu.Add(gpuMs);wall.Add(wallMs);issued.Add(issueClock.Elapsed.TotalMilliseconds); }
          Console.WriteLine(String.Format(System.Globalization.CultureInfo.InvariantCulture,
            "{0},{1},{2},{3},{4:F6},{5:F6},{6:F6},{7:F6},{8:F6},{9:F6},{10}",
            sample?"sample":"warmup",arm,draws,sample?i-DrawProbe.Warmup:i,rewriteClock.Elapsed.TotalMilliseconds,
            issueClock.Elapsed.TotalMilliseconds,flushClock.Elapsed.TotalMilliseconds,mapMs,wallMs,gpuMs,timing.Frequency));
        }
        xs.Add(draws);gpuMed.Add(Median(gpu)*1000);wallMed.Add(Median(wall)*1000);issueMed.Add(Median(issued)*1000);
        Console.WriteLine(String.Format(System.Globalization.CultureInfo.InvariantCulture,
          "median arm={0} draws={1} gpu_us={2:F1} cpu_issue_us={3:F1} cpu_wall_us={4:F1}",arm,draws,Median(gpu)*1000,Median(issued)*1000,Median(wall)*1000));
      }
      // The wall time runs from the clear to the mapped image (the pixel check is outside it).
      Console.WriteLine(String.Format(System.Globalization.CultureInfo.InvariantCulture,
        "slope arm={0} gpu_us_per_draw={1:F3} cpu_issue_us_per_draw={2:F3} cpu_wall_us_per_draw={3:F3} over draws={4}",
        arm,Slope(xs.ToArray(),gpuMed.ToArray()),Slope(xs.ToArray(),issueMed.ToArray()),Slope(xs.ToArray(),wallMed.ToArray()),
        String.Join("/",Array.ConvertAll(DrawProbe.Draws,delegate(int n){return n.ToString();}))));
      return "PASS: NVIDIA D3D11 per-draw timing arm="+arm+", full-image gate on every frame, statistics="+
        (statistics!=IntPtr.Zero?"qualified-separately":"unsupported");
    } finally {
      foreach(IntPtr p in new IntPtr[]{data,vertices,verticesOdd,indices,constants,position,color})if(p!=IntPtr.Zero)Marshal.FreeHGlobal(p);
      foreach(IntPtr p in new IntPtr[]{statistics,end,start,disjoint,cb,ib,vb,raster,layout,ps,vs,psCode,vsCode,rtv,staging,render})
        if(p!=IntPtr.Zero)Marshal.Release(p);
    }
  }
  [DllImport("kernel32.dll",EntryPoint="RtlMoveMemory")] static extern void CopyMemory(IntPtr dst,IntPtr src,UIntPtr bytes);
}

'@
Add-Type -TypeDefinition $src -Language CSharp
if ($CompileOnly) { [DrawGate]::SelfTest(); return }
[DrawProbe]::Quads=$Quads
[DrawProbe]::Shared=$Shared.IsPresent
[DrawProbe]::Samples=$Samples
[DrawProbe]::Warmup=$Warmup
[DrawProbe]::TimeoutSeconds=$TimeoutSeconds
[DrawProbe]::Draws=[int[]]($Draws -split '[,/ ]+' | Where-Object { $_ -ne '' })
[DrawProbe]::Arms=if ($Buffers -eq 'both') { @('static','dynamic') } else { @($Buffers) }
[DrawProbe]::Run()
if (-not [DrawProbe]::Passed) { throw 'No NVIDIA hardware adapter passed the draw gates' }
