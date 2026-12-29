"""Throwaway xsim Device panel prototype. Only receives framed video + menu state."""
import re,struct,sys
from fractions import Fraction
from threading import Thread,Condition
import av
from paint import render as panel
import json

def packet(tag,data):
    return struct.pack(">IB",len(data)+1,tag)+data

def short(data):
    return struct.pack(">H",len(data))+data

class Codec:
    encoder=None
    config=None
    index=0
    def encode(self,frame):
        if self.encoder is None or (frame.width,frame.height)!=(self.encoder.width,self.encoder.height):
            enc=av.CodecContext.create("libx264","w")
            enc.width,enc.height=frame.width,frame.height
            enc.pix_fmt="yuv420p"
            enc.time_base=Fraction(1,30)
            enc.thread_count=3
            enc.options={"preset":"ultrafast","tune":"zerolatency","crf":"18",
                         "x264-params":"keyint=60:repeat-headers=1:annexb=1:bframes=0"}
            self.encoder=enc
        frame.pts=self.index
        self.index+=1
        out=bytearray()
        for encoded in self.encoder.encode(frame):
            unit=bytearray()
            for nalu in re.split(b"\x00\x00\x00?\x01",bytes(encoded)):
                if not nalu: continue
                kind=nalu[0]&31
                if kind==7:
                    self.sps=nalu
                elif kind==8:
                    desc=b"\x01"+self.sps[1:4]+b"\xff\xe1"+short(self.sps)+b"\x01"+short(nalu)
                    if self.config!=desc:
                        self.config=desc
                        out+=packet(1,desc)
                else:
                    unit+=struct.pack(">I",len(nalu))+nalu
            if unit: out+=packet(2 if encoded.is_keyframe else 3,unit)
        return out

def render(frame,state):
    scale=min(1,828/min(frame.width,frame.height))
    width,height=(round(dim*scale/2)*2 for dim in (frame.width,frame.height))
    rgb=frame.reformat(width=width,height=height,format="rgb24").to_image()
    patch,pos=panel(width,height,state)
    rgb.paste(patch,pos,patch)
    return av.VideoFrame.from_image(rgb)

def events(src):
    state=(0,0,0,254/360,23/780)
    frame=None
    while head:=src.read(4):
        n=struct.unpack(">I",head)[0]
        if not 1<=n<=64*1024*1024: raise ValueError("invalid frame size")
        tag=src.read(1)[0]
        body=src.read(n-1)
        if tag==0:
            yield None,state
        elif tag==1:
            decoder=av.CodecContext.create("h264","r")
            decoder.thread_count=1
            decoder.extradata=body
        elif tag in (2,3):
            for frame in decoder.decode(av.Packet(body)):
                yield frame,state
        elif tag==4:
            state=json.loads(body)
            if frame is not None: yield frame,state

def newest(source):
    # Decode reference frames in order, but only composite the most recent frame.
    ready=Condition()
    latest=None
    done=False
    def read():
        nonlocal latest,done
        try:
            for item in source:
                with ready:
                    if item[0] is not None or latest is None: latest=item
                    ready.notify()
        finally:
            with ready:
                done=True
                ready.notify()
    Thread(target=read,daemon=True).start()
    while True:
        with ready:
            ready.wait_for(lambda: latest is not None or done)
            if latest is None: break
            item,latest=latest,None
        yield item

def relay(src,dst,live=False):
    while line:=src.readline():
        dst.write(line)
        if line==b"\r\n": break
    dst.flush()
    codec=Codec()
    previous=None
    source=events(src)
    for frame,state in (newest(source) if live else source):
        if frame is None:
            dst.write(packet(0,b""))
        else:
            data=codec.encode(render(frame,state))
            dst.write(data)
        dst.flush()
        opened,turn=state["opened"],state["turn"]
        if live and frame is not None and data and previous!=(opened,turn):
            print("Device video sent", "expanded" if opened else "collapsed", "turn", turn,file=sys.stderr,flush=True)
            previous=opened,turn

if __name__=="__main__":
    print("Fallback video encoder",file=sys.stderr,flush=True)
    relay(sys.stdin.buffer,sys.stdout.buffer,True)
