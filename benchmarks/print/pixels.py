import pypdfium2 as p, ctypes, numpy as np, sys
compare=ctypes.CDLL(None).memcmp
compare.argtypes=[ctypes.c_void_p,ctypes.c_void_p,ctypes.c_size_t]
for name in ('invoice','table101','orders'):
    a,b=[p.PdfDocument(folder+'-'+name+'.pdf') for folder in ('chrome','foliwarp')]
    assert len(a)==len(b)
    for dpi in [96,144,300,600]:
        diff=bad=0
        for i in range(len(a)):
            pa,pb=a[i],b[i]
            assert pa.get_size()==pb.get_size()
            aa,bb=[q.render(scale=dpi/72) for q in [pa,pb]]
            assert (aa.width,aa.height,aa.stride)==(bb.width,bb.height,bb.stride)
            if compare(aa.buffer,bb.buffer,aa.stride*aa.height):
                bad+=1
                diff+=np.count_nonzero(np.any(aa.to_numpy()!=bb.to_numpy(),axis=2))
            aa.close();bb.close();pa.close();pb.close()
        print(name,dpi,len(a),bad,diff,flush=True)
    a.close();b.close()
