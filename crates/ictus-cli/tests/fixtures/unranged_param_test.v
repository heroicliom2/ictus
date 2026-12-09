// A parameter with no range and no type takes the width of its value
// (IEEE 1364-2005 12.2): `OP` is 7 bits, `SUM` 4, `CMP` 1, while the
// `integer` one and the one holding an unsized number are 32. Each is
// put in a concatenation, where a wrong width moves every bit after it.
module unranged_param_test (
    input  wire        clk,
    output reg  [31:0] cat_out,
    output reg  [63:0] wide_out,
    output reg  [7:0]  pair_out
);
    localparam OP = 7'h13;
    localparam SUM = 4'd3 + 4'd4;
    localparam integer N = 5;
    localparam BIG = 6;
    localparam CMP = OP == 7'h13;

    always @(posedge clk) begin
        cat_out  <= {3'b101, OP, SUM, CMP, 17'h1};
        wide_out <= {N, BIG};
        pair_out <= {OP, CMP};
    end
endmodule
