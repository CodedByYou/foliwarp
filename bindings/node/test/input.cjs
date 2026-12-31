'use strict'
// At 20 CSS pixels per row, 43 rows fill a sheet.
function table(rows) {
  const body = Array.from({length: rows}, (_, i) =>
    '<tr><td>Order ' + i + '</td><td>Item ' + i % 61 +
    '</td><td>Warehouse ' + i % 3 + '</td><td>' + i % 100 + '.99</td></tr>').join('')
  return '<!doctype html><style>@page{size:800px 900px;margin:20px}body{margin:0;font:12px/20px sans-serif}' +
    'table{width:100%;border-spacing:0;table-layout:fixed}td{padding:0}</style><table><tbody>' + body + '</tbody></table>'
}
exports.cases = {
  invoice: '<!doctype html><style>body{font:14px sans-serif}</style><h1>Invoice 42</h1><p>Two items · 12.49</p>',
  table51: table(2151),
  table101: table(4301)
}
