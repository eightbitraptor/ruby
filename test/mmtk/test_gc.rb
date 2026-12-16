# frozen_string_literal: true

require_relative "helper"

module MMTk
  class TestGC < TestCase
    def test_start_from_ractors_while_disabled
      assert_separately([], <<~RUBY)
        Warning[:experimental] = false

        GC.disable
        ractors = 4.times.map do
          Ractor.new do
            10.times { GC.start }
          end
        end
        ractors.each(&:join)

        assert_equal(true, GC.enable)
      RUBY
    end

    %w(Immix StickyImmix).each do |plan|
      define_method(:"test_scanning_moves_embedded_graph_with_generic_ivars_#{plan}") do
        env = {
          "MMTK_PLAN" => plan,
          "MMTK_HEAP_MODE" => "fixed",
          "MMTK_HEAP_MAX" => "64MiB"
        }
        assert_separately([env, "-robjspace", "-rjson"], <<~'RUBY')
          def graph_addresses(graph)
            graph.map do |pair|
              node = pair.left
              [node, pair, node.payload, *node.payload.first(2)].map do |object|
                JSON.parse(ObjectSpace.dump(object)).fetch("address")
              end
            end.transpose
          end

          GC.disable
          node_class = Class.new do
            attr_accessor :payload, :link

            def initialize(payload)
              @payload = payload
              @link = self
            end
          end
          pair_class = Struct.new(:left, :right)
          immediates = [nil, false, true, 0, -1, 42, 1.25, :layout_symbol]
          padding = []
          graph = Array.new(512) do |i|
            16.times { padding << Object.new }
            child = i.to_s
            child.instance_variable_set(:@payload, [i.to_s, Object.new])
            node = node_class.new([i.to_s, child, immediates.dup])
            pair_class.new(node, node)
          end
          before = graph_addresses(graph)
          moved = Array.new(before.length, false)
          moving_before = GC.stat(:moving_gc_count)
          padding = nil
          GC.enable

          4.times do
            2.times { GC.start(full_mark: true) }
            graph.each_with_index do |pair, i|
              node = pair.left
              assert_same(node, pair.right)
              assert_same(node, node.link)
              assert_equal(i.to_s, node.payload[0])
              child = node.payload[1]
              assert_equal(i.to_s, child)
              payload = child.instance_variable_get(:@payload)
              assert_equal(i.to_s, payload.fetch(0))
              assert_instance_of(Object, payload.fetch(1))
              assert_equal(immediates, node.payload[2])
              assert_same(node_class, node.class)
              assert_same(pair_class, pair.class)
            end
            after = graph_addresses(graph)
            moved.each_index { |i| moved[i] ||= before[i] != after[i] }
            before = after
          end

          assert_operator(GC.stat(:moving_gc_count), :>, moving_before, "#{GC.config.inspect}: #{GC.stat.inspect}")
          %w(object struct array string generic_ivar_string).each_with_index do |type, i|
            assert(moved[i], "No #{type} target moved")
          end
        RUBY
      end
    end
  end
end
