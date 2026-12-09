// Signals wider than 64 bits (here 100 and 200), which the frontend
// splits into 64-bit chunks. Every operator that is supported on them,
// with selects and writes that straddle a chunk boundary (bit 64, 128).
module wide_test (
    input  wire         clk,
    input  wire [31:0]  din,
    input  wire [7:0]   idx,
    output wire [31:0]  mid,
    output wire [31:0]  top,
    output wire [7:0]   flags,
    output reg  [15:0]  picked
);
    reg  [199:0] shreg;
    reg  [99:0]  acc;
    wire [199:0] mixed;
    reg  [99:0]  comb_out;

    // A shift register, 32 bits a cycle, with a constant across a boundary.
    always @(posedge clk) begin
        shreg <= {shreg[167:0], din};
        acc[99:60] <= {din, din[7:0]};      // a partial write over bit 64
        acc[59:0]  <= ~acc[99:40];
        picked <= {shreg[idx], shreg[idx + 8'd64], acc[idx[5:0]], 12'h0, shreg[idx[6:0] + 7'd60], |shreg};
    end

    assign mixed = din[0] ? (shreg ^ {acc, acc}) : (shreg & ~{100'h0, acc});

    always @* begin
        comb_out = acc | shreg[150:51];
        if (shreg)
            comb_out[70:60] = 11'h5a5;
    end

    assign mid   = mixed[95:64] ^ comb_out[90:59];
    assign top   = {mixed[199:184], shreg[199:184]};
    assign flags = {shreg == {acc, acc}, shreg != 200'h0, &acc, ^shreg, |comb_out,
                    shreg[127:64] == 64'h0, acc[99:64] != 36'h0, !shreg};
endmodule
