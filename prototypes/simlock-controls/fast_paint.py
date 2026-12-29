"""Prototype control artwork only. No simulator frames are sent to this process."""
from PIL import Image,ImageFont,ImageDraw
from tile import artwork
import json,sys,struct
from functools import lru_cache
@lru_cache(maxsize=20)
def font(size):
    return ImageFont.truetype('/usr/share/fonts/truetype/lato/Lato-Bold.ttf',size)

titles={'tools':'Device tools','more':'More tools','size':'Text size','url':'Open URL','launch':'Launch app','push':'Send notification','location':'Set location','clipboard':'Write clipboard','contrast':'Increase contrast','permission':'App permission','decision':'Permission','biometric':'Biometrics','confirm':'Close active app?'}
names={'url':'Open URL','capture':'Screenshot','launch':'Launch app','size':'Text size','light':'Light mode','dark':'Dark mode','push':'Send push','permission':'Permissions','biometric':'Biometrics','location-access':'Location','reset-location':'Clear location','terminate-now':'Terminate','terminate':'Close app','tools':'Device tools','back':'Cancel','contrast':'Contrast','clipboard':'Clipboard','extra-small':'Extra small','extra-large':'Extra large','extra-extra-large':'XX large','accessibility-medium':'AX medium','accessibility-large':'AX large','accessibility-extra-large':'AX extra large'}
marks={'url':'↗','launch':'▷','capture':'▣','light':'☼','dark':'☾','size':'Aa','shake':'≈','location':'◎','more':'•••','clipboard':'▤','push':'♪','biometric':'◌','contrast':'◐','relaunch':'↻','permission':'✓','reset-location':'⊗','terminate':'×','tools':'‹'}
hints={'url':'https://…  or  myapp://…','launch':'Bundle ID','push':'Alert for the current app','location':'Latitude, longitude','clipboard':'Text for the simulator'}
@lru_cache(maxsize=6)
def main(w,h,turn):
    im=artwork(w,h,True,0,False).copy()
    d=ImageDraw.Draw(im)
    s=im.width/312
    d.rounded_rectangle(tuple(round(n*s) for n in (192,9,254,38)),radius=round(15*s),fill='#263f5b')
    d.text((223*s,23*s),'Tools  ›',anchor='mm',font=font(round(13*s)),fill='#afd7ff')
    return spin(im,turn)

def spin(im,turn):
    return im if not turn else im.transpose([None,Image.Transpose.ROTATE_90,Image.Transpose.ROTATE_180,Image.Transpose.ROTATE_270][turn])

def tools(w,h,t,turn):
    side=round(min(w,h)*312/360)
    s=side/312
    im=Image.new('RGBA',(side,side))
    d=ImageDraw.Draw(im)
    ink='#f5f7fc'
    blue='#abd6ff'
    def box(x,y,x2,y2,r,c):
        d.rounded_rectangle((round(x*s),round(y*s),round(x2*s),round(y2*s)),radius=round(r*s),fill=c)
    def text(x,y,v,size=13,c=ink,anchor='mm',width=260):
        f=font(round(size*s))
        if f.getlength(v)>width*s:
            while v and f.getlength('…'+v)>width*s:v=v[1:]
            v='…'+v
        d.text((round(x*s),round(y*s)),v,fill=c,font=f,anchor=anchor)
    box(.4,.4,311.6,311.6,29,(21,24,32,251))
    page=t['page']
    title=titles[page] if page!='decision' else t['permission'].capitalize()+' access'
    text(18,23,t['notice'] or title,12 if t['notice'] else 16,blue if t['notice'] else ink,anchor='lm',width=171)
    box(192,9,254,38,15,'#263f5b')
    text(223,23,'‹  Back',13,blue)
    box(263,9,292,38,15,'#353a46')
    text(277.5,22,'×',20)
    if t['editing']:
        box(11,48,301,98,12,'#303440')
        text(21,72,(t['text']+'│') if t['text'] else hints[page],14,ink if t['text'] else '#bbc4d1',anchor='lm',width=268)
        for i,row in enumerate(t['rows']):
            for j,c in enumerate(row):
                x,y=11+j*29,108+i*36
                box(x+1,y+1,x+27,y+33,6,'#404653')
                text(x+14,y+16,c,16)
        for a,b,c in [(11,60,'Shift'),(60,110,'ABC' if t['symbols'] else '#+='),(110,162,'Space'),(162,214,'Del'),(214,301,'Open' if page=='url' else 'Apply')]:
            box(a+1,255,b-2,299,9,'#176dca' if a==214 else '#303440')
            text((a+b)/2,276,c,12)
    else:
        for i,key in enumerate(t['buttons']):
            if key=='gap':continue
            x,y=60+96*(i%3),88+84*(i//3)
            box(x-45,y-39,x+45,y+39,16,'#523039' if key=='terminate-now' else '#303440')
            name=names.get(key,key.replace('-',' ').capitalize())
            if key in marks:
                icon=marks[key]
                f=ImageFont.truetype('/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf',round(25*s))
                d.text((x*s,(y-11)*s),icon,anchor='mm',font=f,fill=blue)
                text(x,y+17,name,11,width=86)
            else:
                words=name.split(' ')
                for j,word in enumerate(words):
                    text(x,y+16*(j-(len(words)-1)/2),word,12,ink,width=84)
        if page in ('decision','confirm'):
            text(156,170,'Applies to the foreground app',14,blue)
    return spin(im,turn)

def input_strip(w,h,state):
    side=round(min(w,h)*312/360)
    scale=side/312
    x0,y0,x1,y1=[round(n*scale) for n in (16,56,296,90)]
    im=Image.new("RGBA",(x1-x0,y1-y0),"#303440")
    d=ImageDraw.Draw(im)
    face=font(round(14*scale))
    v=state["input"]+"│"
    if face.getlength(v)>268*scale:
        lo,hi=0,len(v)
        while lo<hi:
            mid=(lo+hi)//2
            if face.getlength('…'+v[mid:])>268*scale:lo=mid+1
            else:hi=mid
        v='…'+v[lo:]
    d.text((round(21*scale)-x0,round(72*scale)-y0),v,font=face,fill="#f5f7fc",anchor="lm")
    turn=state["turn"]
    x,y=[(x0,y0),(y0,side-x1),(side-x1,side-y1),(side-y1,x0)][turn]
    return spin(im,turn),((w-side)//2+x,(h-side)//2+y)

def render(w,h,state):
    if "input" in state:return input_strip(w,h,state)
    t=state['tools']
    if state['opened']:
        im=tools(w,h,t,state['turn']) if t['page'] else main(w,h,state['turn'])
        return im,((w-im.width)//2,(h-im.height)//2)
    im=artwork(w,h,False,0,state['drag'])
    return im,(round(w*state['x']-im.width/2),round(h*state['y']-im.height/2))

if __name__=='__main__':
    previous=None
    for line in sys.stdin.buffer:
        w,h,state=json.loads(line)
        im,(x,y)=render(w,h,state)
        if state.get('opened'):
            im=im.copy()
            im.putalpha(im.getchannel('A').point([v if v<240 else 255 for v in range(256)]))
        sys.stdout.buffer.write(struct.pack('>IIII',x,y,im.width,im.height))
        sys.stdout.buffer.write(im.tobytes())
        sys.stdout.buffer.flush()
        current=(state.get('opened',True),state['turn'])
        if previous!=current:
            print('Rendered artwork',w,h,file=sys.stderr,flush=True)
            previous=current
