`timescale 1ns/1ps
module unranged_param_test_tb;
    reg clk = 0;
    wire [31:0] cat_out;
    wire [63:0] wide_out;
    wire [7:0] pair_out;

    unranged_param_test dut(.clk(clk), .cat_out(cat_out), .wide_out(wide_out),
                            .pair_out(pair_out));

    always #5 clk = ~clk;

    initial begin
        @(negedge clk);
        #1 $display("%0d %0d %0d", cat_out, wide_out, pair_out);
        $finish;
    end
endmodule
