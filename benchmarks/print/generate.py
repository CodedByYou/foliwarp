"""Create two deterministic tables in the working directory."""
from pathlib import Path

template = """<!doctype html><style>@page{size:800px 920px;margin:20px}body{margin:0;font:12px/18px Arial, sans-serif}table{width:100%;border-collapse:collapse;table-layout:fixed}td,th{padding:1px 4px}th{font-weight:400}</style><table><thead><tr><th>Order</th><th>Item</th><th>Store</th><th>Price</th></tr></thead><tbody>"""
for name, indices in [('table101', range(4301)), ('orders', range(1,10001))]:
    rows = ''.join(f'<tr><td>Order {i}</td><td>Item {i%70}</td><td>Warehouse {i%3}</td><td>{i%100}.99</td></tr>' for i in indices)
    Path(name+'.html').write_text(template+rows+'</tbody></table>')
