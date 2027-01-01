// Read the renderer's bytes directly. No printing or filesystem round trip.
import Foundation
import PDFKit

let data = FileHandle.standardInput.readDataToEndOfFile()
guard let pdf = PDFDocument(data: data) else {
    FileHandle.standardError.write(Data("PDFKit rejected the document\n".utf8))
    exit(1)
}
let pages = (0..<pdf.pageCount).map { pdf.page(at: $0)?.string ?? "" }
FileHandle.standardOutput.write(try JSONEncoder().encode(pages))
