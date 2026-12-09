// `initial` blocks: a one-line one, a begin/end one mixing blocking and
// non-blocking writes (the `<=` must see `a` as it was when it ran, 3,
// not the 9 written after it), a branch, an unrolled loop filling an
// array, and a continuous assign reading an initialised register before
// any clock edge.
module initial_test (
    input  wire       clk,
    input  wire       step,
    output reg  [7:0] count,
    output reg  [7:0] flag,
    output wire [7:0] doubled,
    output reg  [3:0] mem_out
);
    reg [7:0] a, b;
    reg [3:0] mem [0:3];
    integer i;

    initial count = 8'd5;
    initial mem_out = 4'd0;

    initial begin
        a = 8'd3;
        b <= a;
        a = 8'd9;
        if (a == 8'd9)
            flag = 8'd1;
        else
            flag = 8'd2;
        for (i = 0; i < 4; i = i + 1)
            mem[i] = i + 4'd10;
    end

    assign doubled = count + count;

    always @(posedge clk) begin
        if (step)
            count <= count + b;
        flag <= flag + a;
        mem_out <= mem[count[1:0]];
    end
endmodule
